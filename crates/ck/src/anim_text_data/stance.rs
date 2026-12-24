//! AnimationStanceData (count=1 creature): the camera-framing stance pose (CK-free).
//!
//! Every self-contained FO76->FO4 creature emits the count=1 form: one stored pose holding the
//! Head and a torso/spine camera-pivot bone in model space at frame 0 of the subgraph's
//! idle/standing clip, plus an identity third slot (count>1 is base-game-`Character`-only). Each
//! bone is a direct model-space frame-0 extraction, with no IK/retarget/solve. The container is
//! byte-identical to the CK output (MirelurkKing, 124 B); bone floats match to the `hkaPose`
//! accumulation residual:
//!
//! 1. load the creature skeleton (`characterassets/skeleton.hkx`) -> reference local pose;
//! 2. extract the idle clip; overlay each animated track's frame-0 local transform
//!    (track->bone via `transformTrackToBoneIndices`, else identity);
//! 3. accumulate local->model with `havok_native::animation::pose::Pose` (the `hkaPose` order;
//!    float-exactness depends on it, so do not hand-roll compose);
//! 4. write slot0 = Head, slot1 = torso pivot (quat W-first), slot2 = identity.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use havok_native::animation::pose::{Pose, PoseSkeleton, QsTransform, quat_normalize};
use havok_native::animation::{SkeletonRecord, extract_clip, parse_skeleton_xml};
use havok_native::api::havok_hkx_to_xml;

use super::bucket_files::{
    AnimationStanceData, StanceDataCodecError, StancePose, StanceSec2Record, StanceTransform,
    animation_stance_data_count1_body, animation_stance_data_headtrack_body,
    animation_stance_data_multipose_body, decode_animation_stance_data_body, stance_sec2_tag,
};
use super::graph::{GraphResolver, PoseRoleProvenance, PoseRoleSourceKey, StancePerspective};
use super::hkx_cache::{FileMemo, path_key};

/// One stored stance slot: quaternion W-FIRST (w,x,y,z) + translation (x,y,z).
type Slot = ([f32; 4], [f32; 3]);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StanceFormKey {
    pub plugin: String,
    pub local: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WeaponRaceFamily {
    pub owner_race: StanceFormKey,
    pub sadd: Option<StanceFormKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WeaponSraf {
    pub role: u16,
    pub perspective: u16,
}

/// RACE subgraph metadata supplied by the emitter adapter. Keyword order and the full authored
/// SAPT list are retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeaponSubgraphMetadata {
    pub race_family: WeaponRaceFamily,
    pub perspective: StancePerspective,
    pub sakd: Vec<StanceFormKey>,
    pub stkd: Vec<StanceFormKey>,
    pub core_behavior: String,
    pub sapt: Vec<String>,
    pub sraf: WeaponSraf,
    pub id: u64,
}

pub struct WeaponStanceRequest<'a> {
    pub target: &'a WeaponSubgraphMetadata,
    /// Base-game family subgraphs with stable ids. Metadata only, not a donor-id cache: every
    /// candidate is re-proven through its behavior graph.
    pub base_family_subgraphs: &'a [WeaponSubgraphMetadata],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StanceDonorSelection {
    pub pose_idx: u8,
    pub variant: u8,
    pub tag: u32,
    pub donor_id: u64,
    pub source: PoseRoleSourceKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StanceProceduralFallback {
    pub pose_idx: u8,
    pub variant: u8,
    pub tags: Vec<u32>,
    pub reason: ProceduralFallbackReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StanceGridProvenance {
    pub donor_records: Vec<StanceDonorSelection>,
    pub procedural_fallbacks: Vec<StanceProceduralFallback>,
    pub donor_record_count: usize,
    pub procedural_record_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProceduralFallbackReason {
    RoleTraversal(String),
    MissingSourceProvenance {
        pose_idx: u8,
        variant: u8,
    },
    MissingDonor {
        pose_idx: u8,
        variant: u8,
    },
    AmbiguousDonor {
        pose_idx: u8,
        variant: u8,
        donor_ids: Vec<u64>,
    },
    MissingDonorTags {
        pose_idx: u8,
        variant: u8,
        donor_id: u64,
        tags: Vec<u32>,
    },
    DonorShape {
        pose_idx: u8,
        variant: u8,
        donor_id: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeaponGridSource {
    NotApplicable,
    Sidestep(StanceGridProvenance),
    Procedural(ProceduralFallbackReason),
}

#[derive(Debug, Clone)]
pub struct WeaponStanceBuild {
    pub body: Vec<u8>,
    pub pose_roles: Vec<PoseRoleProvenance>,
    pub grid_source: WeaponGridSource,
}

#[derive(Debug, thiserror::Error)]
pub enum WeaponStanceBuildError {
    #[error("invalid weapon stance metadata: {0}")]
    InvalidMetadata(String),
    #[error("character skeleton was not found on the supplied roots")]
    SkeletonMissing,
    #[error("character skeleton could not be decoded")]
    SkeletonDecode,
    #[error("character skeleton does not expose the required Head/Chest/Spine stance chain")]
    SkeletonBonesMissing,
    #[error("failed to sample stance clip {0:?}")]
    PoseClipDecode(PathBuf),
    #[error("failed to read base donor {id} at {path:?}: {source}")]
    DonorRead {
        id: u64,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("base donor {id} is not valid AnimationStanceData: {source}")]
    DonorDecode {
        id: u64,
        #[source]
        source: StanceDataCodecError,
    },
    #[error(transparent)]
    Codec(#[from] StanceDataCodecError),
}

/// `QsTransform` rotation is stored (x,y,z,w); the stance file stores (w,x,y,z).
fn to_wxyz(rot_xyzw: [f32; 4]) -> [f32; 4] {
    [rot_xyzw[3], rot_xyzw[0], rot_xyzw[1], rot_xyzw[2]]
}

fn slot_of(m: &QsTransform) -> Slot {
    (to_wxyz(m.rotation), m.translation)
}

/// Strips a leading skeleton side/namespace prefix (`C_`/`L_`/`R_`, and defensively
/// `Camera`/`Bip01`/`NPC `) so a converted creature's `C_Head`/`C_Spine4` bones match the bare
/// `Head`/`Spine*` selectors.
fn strip_side_prefix(name: &str) -> &str {
    for p in ["C_", "L_", "R_", "Camera", "Bip01", "NPC "] {
        if let Some(rest) = name.strip_prefix(p) {
            return rest;
        }
    }
    name
}

fn stripped_eq(name: &str, target: &str) -> bool {
    strip_side_prefix(name).eq_ignore_ascii_case(target)
}

fn stripped_starts_with(name: &str, prefix: &str) -> bool {
    let s = strip_side_prefix(name);
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Head-local look-at offset for the section-2 head-track reference, derived from the Snallygaster
/// level-head CK files; reproduces the look-at target to a few units. The engine recomputes
/// head-track at runtime.
const HEADTRACK_LOCAL_T: [f32; 3] = [53.0, -7.0, 1.5];
const HEADTRACK_LOCAL_Q_XYZW: [f32; 4] = [-0.07, 0.0, -0.25, 0.965];

fn headtrack_lookat(head_model: &QsTransform) -> Slot {
    let local = QsTransform {
        translation: HEADTRACK_LOCAL_T,
        rotation: quat_normalize(&HEADTRACK_LOCAL_Q_XYZW),
        scale: [1.0, 1.0, 1.0],
    };
    let m = QsTransform::compose(head_model, &local);
    // CK stores a unit quaternion; renormalize the composed rotation (the recipe's approximate local
    // quat is not exactly unit, and accumulation drifts).
    (to_wxyz(quat_normalize(&m.rotation)), m.translation)
}

/// Whether the core behavior declares head-tracking (`bGraphWantsHeadTracking` /
/// `isActiveModifier_HeadTracking`), which selects the 174 B converted-creature StanceData
/// (`sec2_count=1`) over the 124 B vanilla form. The signals are inline strings in the behavior
/// packfile, so a raw byte scan avoids a full graph parse.
pub fn behavior_wants_head_tracking(core_behavior_file: &Path) -> bool {
    let Ok(data) = source_vfs::read(core_behavior_file) else {
        return false;
    };
    const SIGS: [&[u8]; 2] = [b"bGraphWantsHeadTracking", b"isActiveModifier_HeadTracking"];
    SIGS.iter()
        .any(|sig| data.windows(sig.len()).any(|w| w == *sig))
}

/// Parsed creature skeletons `(record, pose-skeleton)` by path; `None` if the file is unreadable
/// or has no reference pose.
static SKELETONS: FileMemo<Option<Arc<(SkeletonRecord, PoseSkeleton)>>> = FileMemo::new();
static STANCE_BODIES: FileMemo<Option<Arc<Vec<u8>>>> = FileMemo::new();

pub(super) fn clear_stance_memo() {
    SKELETONS.clear();
    STANCE_BODIES.clear();
}

/// A race's subgraphs share one skeleton, and the parse goes through an hkx->XML conversion, the
/// stance emitter's most expensive step.
fn load_skeleton(skeleton_file: &Path) -> Option<Arc<(SkeletonRecord, PoseSkeleton)>> {
    SKELETONS.get_or_init(&path_key(skeleton_file), || {
        load_skeleton_uncached(skeleton_file).map(Arc::new)
    })
}

fn load_skeleton_uncached(skeleton_file: &Path) -> Option<(SkeletonRecord, PoseSkeleton)> {
    let data = source_vfs::read(skeleton_file).ok()?;
    let xml = havok_hkx_to_xml(&data).ok()?;
    let skd = parse_skeleton_xml(&xml).ok()?;
    let n = skd.bone_names.len();
    if n == 0 || skd.reference_pose.len() != n || skd.parent_indices.len() != n {
        return None;
    }
    let reference_local: Vec<QsTransform> = skd
        .reference_pose
        .iter()
        .map(|b| QsTransform {
            translation: b.t,
            rotation: b.q, // xyzw, as the parser stores it
            scale: b.s,
        })
        .collect();
    let skeleton = PoseSkeleton {
        bone_names: skd.bone_names.clone(),
        parent_indices: skd.parent_indices.clone(),
        reference_local,
    };
    Some((skd, skeleton))
}

/// Samples the model-space frame-0 transforms of `head`/`torso` from the idle clip, as raw
/// `QsTransform`s (rotation xyzw) so the caller can compose the head with the head-track look-at
/// offset for section-2. The clip's frame-0 local transforms overlay the skeleton reference pose;
/// bones the clip does not animate keep their reference local.
fn sample_models(
    skel: &SkeletonRecord,
    pose_skel: &PoseSkeleton,
    clip_file: &Path,
    head: usize,
    torso: usize,
) -> Option<(QsTransform, QsTransform)> {
    let mut pose = sample_model_pose(skel, pose_skel, Some(clip_file))?;
    Some((pose.model_at(head), pose.model_at(torso)))
}

fn sample_model_pose(
    skel: &SkeletonRecord,
    pose_skel: &PoseSkeleton,
    clip_file: Option<&Path>,
) -> Option<Pose> {
    let Some(clip_file) = clip_file else {
        return Some(Pose::from_local(
            pose_skel.clone(),
            pose_skel.reference_local.clone(),
        ));
    };
    let data = source_vfs::read(clip_file).ok()?;
    let xml = havok_hkx_to_xml(&data).ok()?;
    let clip = extract_clip(&xml, Some(skel)).ok()?;

    let mut local = pose_skel.reference_local.clone();
    let n = local.len();
    for (ti, ch) in clip.channels.iter().enumerate() {
        // Track → bone: the binding remap, else by name (identity), else the track index.
        let bi = clip
            .track_to_bone_indices
            .get(ti)
            .map(|x| *x as usize)
            .or_else(|| pose_skel.bone_names.iter().position(|b| *b == ch.bone_name))
            .unwrap_or(ti);
        if bi >= n {
            continue;
        }
        if let Some(r) = ch.rotations.first() {
            local[bi].rotation = r.value;
        }
        if let Some(t) = ch.translations.first() {
            local[bi].translation = t.value;
        }
    }

    Some(Pose::from_local(pose_skel.clone(), local))
}

fn find_bone(names: &[String], target: &str) -> Option<usize> {
    names.iter().position(|n| n.eq_ignore_ascii_case(target))
}

/// Selects the (head, spine-pivot) bone pair for a creature skeleton. slot0 is the Head (or
/// `HeadTwist`) bone, matched prefix-tolerantly (`C_Head`). slot1 is the first ancestor of the
/// head that is neither neck nor head, i.e. the parent of the first neck bone (e.g. `C_Spine4`,
/// parent of `C_Neck1`). That covers the vanilla cases (MirelurkKing `Spine1`, MoleRat `Spine2`,
/// LibertyPrime/SentryBot `Chest`) and converted `C_`-prefixed skeletons.
fn select_head_torso(skel: &PoseSkeleton) -> Option<(usize, usize)> {
    // Tier 1: exact `Head`/`C_Head`, which every vanilla and simply `C_`-prefixed skeleton has.
    // Tier 2 runs only when it finds nothing.
    select_head_torso_exact(skel).or_else(|| select_head_torso_core(skel))
}

fn select_head_torso_exact(skel: &PoseSkeleton) -> Option<(usize, usize)> {
    let head = (0..skel.bone_names.len()).find(|&i| {
        stripped_eq(&skel.bone_names[i], "Head") || stripped_eq(&skel.bone_names[i], "HeadTwist")
    })?;
    let mut ancestors: Vec<usize> = Vec::new();
    let mut cur = skel.parent_indices[head];
    while cur >= 0 {
        let a = cur as usize;
        ancestors.push(a);
        cur = skel.parent_indices[a];
    }
    // Topological pivot: the first ancestor that is neither a neck nor a head bone, the parent of the
    // base of the neck. Falls back to name priority over ancestors, then the immediate parent, never
    // the head itself.
    let torso = ancestors
        .iter()
        .copied()
        .find(|&a| {
            let n = &skel.bone_names[a];
            !stripped_starts_with(n, "Neck") && !stripped_starts_with(n, "Head")
        })
        .or_else(|| {
            ["Spine2", "Spine1", "Chest", "Hub", "Spine", "Pelvis", "COM"]
                .iter()
                .find_map(|p| {
                    ancestors
                        .iter()
                        .copied()
                        .find(|&a| stripped_eq(&skel.bone_names[a], p))
                })
        })
        .or_else(|| ancestors.first().copied())?;
    Some((head, torso))
}

/// Reduces a bone name to its semantic token: drops everything up to and including the last
/// leading `C_`/`L_`/`R_` side marker (custom namespaces such as `Mothman_BN_C_Head`,
/// `HB_C_Head`, `jnt_C_head`), then strips surrounding digits (`C_00Head1`/`C_head00` -> `Head`).
/// Converted FO76 creature skeletons carry author prefixes that the plain `strip_side_prefix`
/// cannot see.
fn bone_core(name: &str) -> &str {
    let bytes = name.as_bytes();
    let mut cut = 0usize;
    for i in 0..name.len() {
        if i == 0 || bytes[i - 1] == b'_' {
            for m in ["C_", "L_", "R_"] {
                if name[i..].starts_with(m) {
                    cut = i + m.len();
                }
            }
        }
    }
    name[cut..].trim_matches(|c: char| c.is_ascii_digit())
}

fn core_eq(name: &str, target: &str) -> bool {
    bone_core(name).eq_ignore_ascii_case(target)
}

fn core_starts_with(name: &str, prefix: &str) -> bool {
    let s = bone_core(name);
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Tier-2 head/torso selection for converted skeletons with no exact `Head` bone: match the head
/// via `bone_core`, then take the first ancestor that is neither neck nor head as the pivot.
/// Headless rigs (Grafton: top bone `Grafton_BN_C_Spine4`) return `None`: the CK headless pose
/// matches no bone's frame-0 model transform (nearest bone over 40 units), so stance stays absent.
fn select_head_torso_core(skel: &PoseSkeleton) -> Option<(usize, usize)> {
    let head = (0..skel.bone_names.len()).find(|&i| {
        core_eq(&skel.bone_names[i], "Head") || core_eq(&skel.bone_names[i], "HeadTwist")
    })?;
    let mut ancestors: Vec<usize> = Vec::new();
    let mut cur = skel.parent_indices[head];
    while cur >= 0 {
        let a = cur as usize;
        ancestors.push(a);
        cur = skel.parent_indices[a];
    }
    let torso = ancestors
        .iter()
        .copied()
        .find(|&a| {
            let n = &skel.bone_names[a];
            !core_starts_with(n, "Neck") && !core_starts_with(n, "Head")
        })
        .or_else(|| ancestors.first().copied())?;
    Some((head, torso))
}

/// Builds the count=1 stance body from an explicit head/torso bone pair (the validation entry,
/// which pins the bones against known CK output). `None` if a bone is missing or the skeleton/clip
/// cannot be sampled.
pub fn emit_stance_count1(
    skeleton_file: &Path,
    clip_file: &Path,
    head_name: &str,
    torso_name: &str,
) -> Option<Vec<u8>> {
    let skeleton = load_skeleton(skeleton_file)?;
    let (skd, pose_skel) = &*skeleton;
    let head = find_bone(&pose_skel.bone_names, head_name)?;
    let torso = find_bone(&pose_skel.bone_names, torso_name)?;
    let (head_m, torso_m) = sample_models(&skd, &pose_skel, clip_file, head, torso)?;
    Some(animation_stance_data_count1_body(
        slot_of(&head_m),
        slot_of(&torso_m),
    ))
}

/// Builds the stance body for a creature, auto-selecting head + spine pivot. With `head_tracking`,
/// emits the 174 B converted-creature form with a section-2 look-at reference; otherwise the 124 B
/// vanilla form. `None` if the skeleton has no head bone or the idle clip cannot be sampled; the
/// caller then writes no file, since a missing stance degrades gracefully and a wrong one does not.
pub fn emit_stance_for_creature(
    skeleton_file: &Path,
    idle_clip_file: &Path,
    head_tracking: bool,
) -> Option<Vec<u8>> {
    // Pure in its three inputs, and a race's subgraphs usually resolve to the same (skeleton, idle
    // clip) pair: a race emits one stance file per subgraph but has only a handful of distinct poses.
    let key = format!(
        "{}|{}|{head_tracking}",
        path_key(skeleton_file),
        path_key(idle_clip_file)
    );
    let body = STANCE_BODIES.get_or_init(&key, || {
        emit_stance_for_creature_uncached(skeleton_file, idle_clip_file, head_tracking)
            .map(Arc::new)
    })?;
    Some((*body).clone())
}

fn emit_stance_for_creature_uncached(
    skeleton_file: &Path,
    idle_clip_file: &Path,
    head_tracking: bool,
) -> Option<Vec<u8>> {
    let skeleton = load_skeleton(skeleton_file)?;
    let (skd, pose_skel) = &*skeleton;
    let (head, torso) = select_head_torso(&pose_skel)?;
    let (head_m, torso_m) = sample_models(&skd, &pose_skel, idle_clip_file, head, torso)?;
    let (slot0, slot1) = (slot_of(&head_m), slot_of(&torso_m));
    Some(if head_tracking {
        animation_stance_data_headtrack_body(slot0, slot1, headtrack_lookat(&head_m))
    } else {
        animation_stance_data_count1_body(slot0, slot1)
    })
}

const STANCE_IDENTITY: StanceTransform = ([1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0]);

struct ResolvedDonor {
    id: u64,
    sapt: Vec<String>,
    sources: HashSet<PoseRoleSourceKey>,
    data: AnimationStanceData,
}

struct CatalogDonor {
    metadata: WeaponSubgraphMetadata,
    resolved: ResolvedDonor,
}

/// Construct once per emission run so base behavior provenance and donor files are decoded once
/// for the whole weapon set.
pub struct WeaponStanceBuilder {
    skel: SkeletonRecord,
    pose_skel: PoseSkeleton,
    roots: Vec<PathBuf>,
    resolver: GraphResolver,
    donors: Vec<CatalogDonor>,
    role_samples: RoleSamples,
}

/// The stance bones' model transforms per pose clip (`""` is the reference pose). A weapon's
/// subgraphs sample the same few clips, and each sample decodes the whole clip through XML.
type RoleSamples = FileMemo<Option<RoleSample>>;

/// One pose clip's stance samples: the first section's [lower spine, upper torso, head] model
/// slots, and where the skeleton has a `Weapon` bone, that bone's model slot.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RoleSample {
    slots: [StanceTransform; 3],
    weapon: Option<StanceTransform>,
}

/// A section-2 aim record's centres per channel and the point the aim chain turns them about.
/// FO4's own 3P records (player hunting rifle, minigun) centre channels 0 and 1 on the `Weapon`
/// bone in model space, and each grid cell is the centre turned about the pose's lower spine
/// (Spine2). Their channel 2 is a head-track look-at 58 units ahead of the head (the creature
/// recipe puts a human's 50 units over it), so channel 2 keeps the first section's head slot.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AimCenters {
    channels: [StanceTransform; 3],
    pivot: [f32; 3],
}

enum DonorProfile {
    Grid {
        records: Vec<StanceSec2Record>,
        provenance: StanceGridProvenance,
    },
    Trivial,
}

fn family_overlaps(left: &WeaponRaceFamily, right: &WeaponRaceFamily) -> bool {
    [
        &left.owner_race,
        left.sadd.as_ref().unwrap_or(&left.owner_race),
    ]
    .into_iter()
    .any(|left_key| {
        [
            &right.owner_race,
            right.sadd.as_ref().unwrap_or(&right.owner_race),
        ]
        .into_iter()
        .any(|right_key| left_key == right_key)
    })
}

fn ordered_stkd_context_matches(left: &[StanceFormKey], right: &[StanceFormKey]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(target, donor)| {
            !target.plugin.eq_ignore_ascii_case("Fallout4.esm") || target == donor
        })
}

fn metadata_can_supply_donor(
    target: &WeaponSubgraphMetadata,
    donor: &WeaponSubgraphMetadata,
) -> bool {
    target.id != donor.id
        && target.perspective == donor.perspective
        && target.sraf == donor.sraf
        && target
            .core_behavior
            .eq_ignore_ascii_case(&donor.core_behavior)
        && target.sakd == donor.sakd
        && ordered_stkd_context_matches(&target.stkd, &donor.stkd)
        && family_overlaps(&target.race_family, &donor.race_family)
}

fn metadata_owns_donor_context(
    target: &WeaponSubgraphMetadata,
    donor: &WeaponSubgraphMetadata,
) -> bool {
    target.id != donor.id
        && target.perspective == donor.perspective
        && target.sraf == donor.sraf
        && target
            .core_behavior
            .eq_ignore_ascii_case(&donor.core_behavior)
        && target.sakd.len() == donor.sakd.len()
        && target.sakd.first() == donor.sakd.first()
        && ordered_stkd_context_matches(&target.stkd, &donor.stkd)
        && family_overlaps(&target.race_family, &donor.race_family)
}

fn metadata_owns_relaxed_role_context(
    target: &WeaponSubgraphMetadata,
    donor: &WeaponSubgraphMetadata,
) -> bool {
    target.id != donor.id
        && target.perspective == donor.perspective
        && target.sraf == donor.sraf
        && target
            .core_behavior
            .eq_ignore_ascii_case(&donor.core_behavior)
        && target.sakd == donor.sakd
        && family_overlaps(&target.race_family, &donor.race_family)
}

fn owns_power_armor_animation_branch(metadata: &WeaponSubgraphMetadata) -> bool {
    metadata.sapt.first().is_some_and(|branch| {
        branch
            .replace('/', "\\")
            .to_ascii_lowercase()
            .starts_with("actors\\powerarmor\\")
    })
}

fn metadata_may_supply_donor(
    target: &WeaponSubgraphMetadata,
    donor: &WeaponSubgraphMetadata,
) -> bool {
    if target.perspective == StancePerspective::FirstPerson && target.sraf.perspective != 0 {
        return false;
    }
    // Role traversal can normalize first-person metadata to third person. Defer that comparison
    // until both graphs have resolved their actual perspective.
    let mut donor = donor.clone();
    donor.perspective = target.perspective;
    metadata_can_supply_donor(target, &donor)
        || metadata_owns_donor_context(target, &donor)
        || metadata_owns_relaxed_role_context(target, &donor)
}

fn channels_for_pose(pose_idx: u8, perspective: StancePerspective) -> &'static [u8] {
    const THREE: &[u8] = &[0, 1, 2];
    const TWO: &[u8] = &[0, 1];
    match perspective {
        StancePerspective::FirstPerson => THREE,
        StancePerspective::ThirdPerson if pose_idx < 2 => THREE,
        StancePerspective::ThirdPerson => TWO,
    }
}

fn same_role_source_ignoring_sapt_index(
    left: &PoseRoleSourceKey,
    right: &PoseRoleSourceKey,
) -> bool {
    left.pose_idx == right.pose_idx
        && left.variant == right.variant
        && left.behavior == right.behavior
        && left.branch_ordinal == right.branch_ordinal
        && left.clip_generator == right.clip_generator
        && left.animation_leaf == right.animation_leaf
        && left.sapt_branch == right.sapt_branch
}

fn sapt_overlap(target: &[String], donor: &[String]) -> usize {
    let donor: HashSet<_> = donor
        .iter()
        .map(|branch| branch.replace('/', "\\").to_ascii_lowercase())
        .collect();
    target
        .iter()
        .map(|branch| branch.replace('/', "\\").to_ascii_lowercase())
        .filter(|branch| donor.contains(branch))
        .count()
}

fn donor_profile(
    roles: &[PoseRoleProvenance],
    target_sapt: &[String],
    donors: &[&ResolvedDonor],
    context_donors: &[&ResolvedDonor],
    relaxed_context_donors: &[&ResolvedDonor],
    perspective: StancePerspective,
    centers: &HashMap<(u8, u8), AimCenters>,
    traversal_failure: Option<ProceduralFallbackReason>,
) -> DonorProfile {
    let by_role: HashMap<(u8, u8), &PoseRoleProvenance> = roles
        .iter()
        .map(|role| ((role.pose_idx, role.variant), role))
        .collect();
    let target_sources: HashSet<PoseRoleSourceKey> = roles
        .iter()
        .filter_map(PoseRoleProvenance::source_key)
        .collect();
    let pose_count = match perspective {
        StancePerspective::FirstPerson => 2,
        StancePerspective::ThirdPerson => 6,
    };
    let mut records = Vec::new();
    let mut donor_records = Vec::new();
    let mut procedural_fallbacks = Vec::new();
    let mut procedural_record_count = 0;
    for pose_idx in 0..pose_count {
        for variant in 0..=1 {
            let tags: Vec<u32> = channels_for_pose(pose_idx, perspective)
                .iter()
                .map(|channel| stance_sec2_tag(pose_idx, variant, *channel))
                .collect();
            let role = by_role.get(&(pose_idx, variant)).copied();
            let source = role.and_then(PoseRoleProvenance::source_key);
            let mut matching: Vec<&ResolvedDonor> = source
                .as_ref()
                .map(|source| {
                    donors
                        .iter()
                        .copied()
                        .filter(|donor| donor.sources.contains(source))
                        .collect()
                })
                .unwrap_or_default();
            if matching.is_empty() {
                matching = source
                    .as_ref()
                    .map(|source| {
                        context_donors
                            .iter()
                            .copied()
                            .filter(|donor| donor.sources.contains(source))
                            .collect()
                    })
                    .unwrap_or_default();
            }
            let mut used_relaxed_sapt_index = false;
            if matching.is_empty() {
                matching = source
                    .as_ref()
                    .map(|source| {
                        relaxed_context_donors
                            .iter()
                            .copied()
                            .filter(|donor| {
                                donor.sources.iter().any(|candidate| {
                                    same_role_source_ignoring_sapt_index(source, candidate)
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                used_relaxed_sapt_index = !matching.is_empty();
            }
            matching.sort_by(|left, right| {
                sapt_overlap(target_sapt, &right.sapt)
                    .cmp(&sapt_overlap(target_sapt, &left.sapt))
                    .then_with(|| left.id.cmp(&right.id))
            });
            matching.dedup_by_key(|donor| donor.id);
            let mut provenance_groups: Vec<Vec<&ResolvedDonor>> = Vec::new();
            for donor in matching.iter().copied() {
                if let Some(group) = provenance_groups
                    .iter_mut()
                    .find(|group| group[0].sources == donor.sources)
                {
                    group.push(donor);
                } else {
                    provenance_groups.push(vec![donor]);
                }
            }

            let reason = if let Some(reason) = traversal_failure.clone() {
                Some(reason)
            } else if source.is_none() {
                Some(ProceduralFallbackReason::MissingSourceProvenance { pose_idx, variant })
            } else if matching.is_empty() {
                Some(ProceduralFallbackReason::MissingDonor { pose_idx, variant })
            } else if !used_relaxed_sapt_index
                && (provenance_groups.len() > 1
                    || (provenance_groups[0].len() > 1
                        && provenance_groups[0][0].sources != target_sources))
            {
                Some(ProceduralFallbackReason::AmbiguousDonor {
                    pose_idx,
                    variant,
                    donor_ids: provenance_groups
                        .iter()
                        .flatten()
                        .map(|donor| donor.id)
                        .collect(),
                })
            } else {
                let donor = matching[0];
                let missing: Vec<u32> = tags
                    .iter()
                    .copied()
                    .filter(|tag| donor.data.sec2_by_tag(*tag).is_none())
                    .collect();
                if !missing.is_empty() {
                    Some(ProceduralFallbackReason::MissingDonorTags {
                        pose_idx,
                        variant,
                        donor_id: donor.id,
                        tags: missing,
                    })
                } else if !tags.iter().all(|tag| {
                    donor
                        .data
                        .sec2_by_tag(*tag)
                        .is_some_and(StanceSec2Record::is_grid)
                }) {
                    Some(ProceduralFallbackReason::DonorShape {
                        pose_idx,
                        variant,
                        donor_id: donor.id,
                    })
                } else {
                    for tag in &tags {
                        records.push(donor.data.sec2_by_tag(*tag).unwrap().clone());
                        donor_records.push(StanceDonorSelection {
                            pose_idx,
                            variant,
                            tag: *tag,
                            donor_id: donor.id,
                            source: source.clone().unwrap(),
                        });
                    }
                    None
                }
            };

            if let Some(reason) = reason {
                let stance = centers[&(pose_idx, variant)];
                for (channel, tag) in channels_for_pose(pose_idx, perspective).iter().zip(&tags) {
                    let center = stance.channels[usize::from(*channel)];
                    records.push(StanceSec2Record::grid(
                        *tag,
                        center,
                        procedural_aim_grid(center, stance.pivot),
                    ));
                }
                procedural_record_count += tags.len();
                procedural_fallbacks.push(StanceProceduralFallback {
                    pose_idx,
                    variant,
                    tags,
                    reason,
                });
            }
        }
    }

    DonorProfile::Grid {
        records,
        provenance: StanceGridProvenance {
            donor_record_count: donor_records.len(),
            procedural_record_count,
            donor_records,
            procedural_fallbacks,
        },
    }
}

fn find_character_skeleton(mod_root: &Path, base_root: &Path) -> Option<PathBuf> {
    let relative = Path::new("Actors/Character/CharacterAssets/skeleton.hkx");
    [mod_root, base_root]
        .into_iter()
        .map(|root| root.join(relative))
        .find(|path| source_vfs::is_file(&path))
}

fn select_weapon_stance_bones(skeleton: &PoseSkeleton) -> Option<(usize, usize, usize)> {
    let (head, upper) = select_head_torso(skeleton)?;
    let lower = usize::try_from(*skeleton.parent_indices.get(upper)?).ok()?;
    Some((head, upper, lower))
}

fn subtract_stance_height(transform: &mut StanceTransform) {
    transform.1[2] -= 40.0;
}

fn sample_weapon_role(
    skel: &SkeletonRecord,
    pose_skel: &PoseSkeleton,
    clip: Option<&Path>,
    bones: (usize, usize, usize),
    samples: &RoleSamples,
) -> Result<RoleSample, WeaponStanceBuildError> {
    samples
        .get_or_init(&clip.map(path_key).unwrap_or_default(), || {
            let mut pose = sample_model_pose(skel, pose_skel, clip)?;
            let (head, upper, lower) = bones;
            let weapon = find_bone(&pose_skel.bone_names, "Weapon").map(|weapon| slot_of(&pose.model_at(weapon)));
            Some(RoleSample {
                slots: [slot_of(&pose.model_at(lower)), slot_of(&pose.model_at(upper)), slot_of(&pose.model_at(head))],
                weapon,
            })
        })
        .ok_or_else(|| {
            WeaponStanceBuildError::PoseClipDecode(
                clip.map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("<reference-pose>")),
            )
        })
}

fn build_weapon_first_section(
    skel: &SkeletonRecord,
    pose_skel: &PoseSkeleton,
    roles: &[PoseRoleProvenance],
    perspective: StancePerspective,
    samples: &RoleSamples,
) -> Result<(Vec<StancePose>, HashMap<(u8, u8), AimCenters>), WeaponStanceBuildError> {
    let bones = select_weapon_stance_bones(pose_skel)
        .ok_or(WeaponStanceBuildError::SkeletonBonesMissing)?;
    let pose_count = match perspective {
        StancePerspective::FirstPerson => 2,
        StancePerspective::ThirdPerson => 6,
    };
    let by_role: HashMap<(u8, u8), &PoseRoleProvenance> = roles
        .iter()
        .map(|role| ((role.pose_idx, role.variant), role))
        .collect();
    // The first section's slots are stored bind-relative, `center_q = bind_model_q[bone]^-1 *
    // stance_model_q[bone]`, not the absolute model-space rotation `sample_weapon_role` returns; the
    // `variant == 0` branch below passes `clip = None`, so its slots are identity. Translation stays
    // absolute. The section-2 aim records take their own centres (`AimCenters`).
    let bind = sample_weapon_role(skel, pose_skel, None, bones, samples)?.slots;

    let mut poses = Vec::with_capacity(pose_count * 2);
    let mut centers = HashMap::with_capacity(pose_count * 2);
    for pose_idx in 0..pose_count as u8 {
        for variant in 0..=1 {
            let derived_crouch = perspective == StancePerspective::FirstPerson && pose_idx == 1;
            let source_pose = if derived_crouch { 0 } else { pose_idx };
            let clip = if variant == 0 {
                None
            } else {
                by_role
                    .get(&(source_pose, variant))
                    .and_then(|role| role.effective_clip.as_deref())
            };
            let sample = sample_weapon_role(skel, pose_skel, clip, bones, samples)?;
            let mut channel_centers = sample.slots;
            for (centre, bind_slot) in channel_centers.iter_mut().zip(bind.iter()) {
                centre.0 = wxyz_mul(wxyz_conj(bind_slot.0), centre.0);
            }
            if derived_crouch {
                for transform in &mut channel_centers {
                    subtract_stance_height(transform);
                }
            }
            let slots = match perspective {
                StancePerspective::FirstPerson => {
                    [channel_centers[2], channel_centers[1], STANCE_IDENTITY]
                }
                StancePerspective::ThirdPerson => {
                    [channel_centers[2], channel_centers[1], channel_centers[0]]
                }
            };
            poses.push(StancePose {
                pose_idx,
                variant,
                slots,
            });
            // A 3P aim record centres on the gun in the pose's own clip. Variant 0 has no clip of its own
            // above (the reference pose), but FO4's variant-0 records hold the same gun as variant 1 (player
            // hunting rifle: 1 unit and 1.5 deg apart). Centred on the spine and bind-relative, FNV/FO3 guns,
            // which never match a donor, aimed up and then right of the crosshair.
            let aim = if perspective == StancePerspective::ThirdPerson {
                let aim_clip = by_role
                    .get(&(source_pose, variant))
                    .or_else(|| by_role.get(&(source_pose, 1)))
                    .and_then(|role| role.effective_clip.as_deref());
                let aim = sample_weapon_role(skel, pose_skel, aim_clip, bones, samples)?;
                aim.weapon.map(|gun| AimCenters { channels: [gun, gun, channel_centers[2]], pivot: aim.slots[0].1 })
            } else {
                None
            };
            centers.insert(
                (pose_idx, variant),
                aim.unwrap_or(AimCenters { channels: channel_centers, pivot: sample.slots[0].1 }),
            );
        }
    }
    Ok((poses, centers))
}

fn wxyz_conj(q: [f32; 4]) -> [f32; 4] {
    [q[0], -q[1], -q[2], -q[3]]
}

fn wxyz_mul(left: [f32; 4], right: [f32; 4]) -> [f32; 4] {
    let [lw, lx, ly, lz] = left;
    let [rw, rx, ry, rz] = right;
    [
        lw * rw - lx * rx - ly * ry - lz * rz,
        lw * rx + lx * rw + ly * rz - lz * ry,
        lw * ry - lx * rz + ly * rw + lz * rx,
        lw * rz + lx * ry - ly * rx + lz * rw,
    ]
}

/// The model-space turn of an aim cell: pitch raises +Y toward +Z, yaw swings it toward +X (FO4's
/// grids: the yaw -60 column points the gun 60 deg toward -X).
fn rotation_vector_quat(pitch_degrees: f32, yaw_degrees: f32) -> [f32; 4] {
    let pitch = pitch_degrees.to_radians();
    let yaw = yaw_degrees.to_radians();
    let angle = pitch.hypot(yaw);
    if angle == 0.0 {
        return [1.0, 0.0, 0.0, 0.0];
    }
    let scale = (angle * 0.5).sin() / angle;
    [(angle * 0.5).cos(), pitch * scale, 0.0, -yaw * scale]
}

fn wxyz_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let [_, x, y, z] = wxyz_mul(wxyz_mul(q, [0.0, v[0], v[1], v[2]]), wxyz_conj(q));
    [x, y, z]
}

/// The 7x5 yaw/pitch grid (yaw-major, -60..60 by 20; pitch -60..60 by 30, the record header's) of
/// `center` turned in model space about `pivot`, as FO4's aim chain turns the gun about the spine:
/// within 3.5 deg mean (10 at the corners) of FO4's own cells.
fn procedural_aim_grid(center: StanceTransform, pivot: [f32; 3]) -> Vec<StanceTransform> {
    const YAWS: [f32; 7] = [-60.0, -40.0, -20.0, 0.0, 20.0, 40.0, 60.0];
    const PITCHES: [f32; 5] = [-60.0, -30.0, 0.0, 30.0, 60.0];
    let offset: [f32; 3] = std::array::from_fn(|axis| center.1[axis] - pivot[axis]);
    let mut cells = Vec::with_capacity(35);
    for yaw in YAWS {
        for pitch in PITCHES {
            let turn = rotation_vector_quat(pitch, yaw);
            let turned = wxyz_rotate(turn, offset);
            cells.push((wxyz_mul(turn, center.0), std::array::from_fn(|axis| pivot[axis] + turned[axis])));
        }
    }
    cells
}

fn generated_records(
    centers: &HashMap<(u8, u8), AimCenters>,
    perspective: StancePerspective,
    grid: bool,
) -> Vec<StanceSec2Record> {
    let pose_count = match perspective {
        StancePerspective::FirstPerson => 2,
        StancePerspective::ThirdPerson => 6,
    };
    let mut records = Vec::new();
    for pose_idx in 0..pose_count {
        for variant in 0..=1 {
            let stance = centers[&(pose_idx, variant)];
            for channel in channels_for_pose(pose_idx, perspective) {
                let center = stance.channels[usize::from(*channel)];
                let tag = stance_sec2_tag(pose_idx, variant, *channel);
                records.push(if grid {
                    StanceSec2Record::grid(tag, center, procedural_aim_grid(center, stance.pivot))
                } else {
                    StanceSec2Record::trivial(tag, center)
                });
            }
        }
    }
    records
}

fn load_donor_catalog(
    base_family_subgraphs: &[WeaponSubgraphMetadata],
    resolver: &mut GraphResolver,
    base_stance_data_root: &Path,
) -> Result<Vec<CatalogDonor>, WeaponStanceBuildError> {
    let mut donors = Vec::new();
    for metadata in base_family_subgraphs {
        let path = base_stance_data_root.join(format!("{}.txt", metadata.id));
        if !source_vfs::is_file(&path) {
            continue;
        }
        let (perspective, roles) = if metadata.perspective == StancePerspective::FirstPerson
            && metadata.sraf.perspective == 0
            && !owns_power_armor_animation_branch(metadata)
        {
            match resolver.resolve_stance_pose_roles(
                &metadata.core_behavior,
                &metadata.sapt,
                StancePerspective::ThirdPerson,
            ) {
                Ok(roles) => (StancePerspective::ThirdPerson, roles),
                Err(_) => {
                    let Ok(roles) = resolver.resolve_stance_pose_roles(
                        &metadata.core_behavior,
                        &metadata.sapt,
                        StancePerspective::FirstPerson,
                    ) else {
                        continue;
                    };
                    (StancePerspective::FirstPerson, roles)
                }
            }
        } else {
            let Ok(roles) = resolver.resolve_stance_pose_roles(
                &metadata.core_behavior,
                &metadata.sapt,
                metadata.perspective,
            ) else {
                continue;
            };
            (metadata.perspective, roles)
        };
        let sources: HashSet<PoseRoleSourceKey> = roles
            .iter()
            .filter_map(PoseRoleProvenance::source_key)
            .collect();
        if sources.is_empty() {
            continue;
        }
        let body = source_vfs::read(&path).map_err(|source| WeaponStanceBuildError::DonorRead {
            id: metadata.id,
            path: path.clone(),
            source,
        })?;
        let data = match decode_animation_stance_data_body(&body) {
            Ok(data) => data,
            Err(StanceDataCodecError::Section2Size(_)) => continue,
            Err(source) => {
                return Err(WeaponStanceBuildError::DonorDecode {
                    id: metadata.id,
                    source,
                });
            }
        };
        let mut normalized_metadata = metadata.clone();
        normalized_metadata.perspective = perspective;
        donors.push(CatalogDonor {
            metadata: normalized_metadata,
            resolved: ResolvedDonor {
                id: metadata.id,
                sapt: metadata.sapt.clone(),
                sources,
                data,
            },
        });
    }
    Ok(donors)
}

impl WeaponStanceBuilder {
    pub(super) fn for_targets(
        base_family_subgraphs: &[WeaponSubgraphMetadata],
        targets: &[&WeaponSubgraphMetadata],
        mod_meshes_root: &Path,
        base_meshes_root: &Path,
        base_stance_data_root: &Path,
    ) -> Result<Self, WeaponStanceBuildError> {
        let candidates: Vec<_> = base_family_subgraphs
            .iter()
            .filter(|donor| {
                targets
                    .iter()
                    .any(|target| metadata_may_supply_donor(target, donor))
            })
            .cloned()
            .collect();
        Self::new(
            &candidates,
            mod_meshes_root,
            base_meshes_root,
            base_stance_data_root,
        )
    }

    pub(super) fn donor_count(&self) -> usize {
        self.donors.len()
    }

    pub fn new(
        base_family_subgraphs: &[WeaponSubgraphMetadata],
        mod_meshes_root: &Path,
        base_meshes_root: &Path,
        base_stance_data_root: &Path,
    ) -> Result<Self, WeaponStanceBuildError> {
        let skeleton_file = find_character_skeleton(mod_meshes_root, base_meshes_root)
            .ok_or(WeaponStanceBuildError::SkeletonMissing)?;
        let (skel, pose_skel) = (*load_skeleton(&skeleton_file)
            .ok_or(WeaponStanceBuildError::SkeletonDecode)?)
        .clone();
        let roots = vec![mod_meshes_root.to_path_buf(), base_meshes_root.to_path_buf()];
        let mut resolver = GraphResolver::new(roots.clone());
        let donors =
            load_donor_catalog(base_family_subgraphs, &mut resolver, base_stance_data_root)?;
        Ok(Self {
            skel,
            pose_skel,
            roots,
            resolver,
            donors,
            role_samples: FileMemo::new(),
        })
    }

    pub fn build(
        &mut self,
        target: &WeaponSubgraphMetadata,
    ) -> Result<WeaponStanceBuild, WeaponStanceBuildError> {
        let mut resolver = std::mem::replace(&mut self.resolver, GraphResolver::new(Vec::new()));
        let build = self.build_with(&mut resolver, target);
        self.resolver = resolver;
        build
    }

    /// A cold resolver over the same roots, so workers can call [`Self::build_with`] in parallel. The
    /// resolver only caches, so which one serves a target never matters.
    pub(super) fn new_resolver(&self) -> GraphResolver {
        GraphResolver::new(self.roots.clone())
    }

    pub(super) fn build_with(
        &self,
        resolver: &mut GraphResolver,
        target: &WeaponSubgraphMetadata,
    ) -> Result<WeaponStanceBuild, WeaponStanceBuildError> {
        if target.core_behavior.is_empty() || target.sapt.is_empty() {
            return Err(WeaponStanceBuildError::InvalidMetadata(
                "SGNM and the full SAPT list are required".to_string(),
            ));
        }
        let (perspective, resolved_roles) = if target.perspective == StancePerspective::FirstPerson
            && target.sraf.perspective == 0
            && !owns_power_armor_animation_branch(target)
        {
            match resolver.resolve_stance_pose_roles(
                &target.core_behavior,
                &target.sapt,
                StancePerspective::ThirdPerson,
            ) {
                Ok(roles) => (StancePerspective::ThirdPerson, Ok(roles)),
                Err(_) => (
                    StancePerspective::FirstPerson,
                    resolver.resolve_stance_pose_roles(
                        &target.core_behavior,
                        &target.sapt,
                        StancePerspective::FirstPerson,
                    ),
                ),
            }
        } else {
            (
                target.perspective,
                resolver.resolve_stance_pose_roles(
                    &target.core_behavior,
                    &target.sapt,
                    target.perspective,
                ),
            )
        };
        let traversal_failure = resolved_roles
            .as_ref()
            .err()
            .map(|error| ProceduralFallbackReason::RoleTraversal(error.to_string()));
        let pose_roles = resolved_roles.unwrap_or_default();
        let (poses, centers) = build_weapon_first_section(
            &self.skel,
            &self.pose_skel,
            &pose_roles,
            perspective,
            &self.role_samples,
        )?;
        let mut target_context = target.clone();
        target_context.perspective = perspective;
        let mut donors: Vec<&ResolvedDonor> = self
            .donors
            .iter()
            .filter(|donor| metadata_can_supply_donor(&target_context, &donor.metadata))
            .map(|donor| &donor.resolved)
            .collect();
        let context_donors: Vec<&ResolvedDonor> = self
            .donors
            .iter()
            .filter(|donor| metadata_owns_donor_context(&target_context, &donor.metadata))
            .map(|donor| &donor.resolved)
            .collect();
        let relaxed_context_donors: Vec<&ResolvedDonor> = self
            .donors
            .iter()
            .filter(|donor| metadata_owns_relaxed_role_context(&target_context, &donor.metadata))
            .map(|donor| &donor.resolved)
            .collect();
        if donors.is_empty() {
            donors = context_donors.clone();
        }
        let profile =
            if perspective == StancePerspective::FirstPerson && target.sraf.perspective != 0 {
                DonorProfile::Trivial
            } else {
                donor_profile(
                    &pose_roles,
                    &target.sapt,
                    &donors,
                    &context_donors,
                    &relaxed_context_donors,
                    perspective,
                    &centers,
                    traversal_failure,
                )
            };
        let (sec2, grid_source) = match profile {
            DonorProfile::Grid {
                records,
                provenance,
            } => (records, WeaponGridSource::Sidestep(provenance)),
            DonorProfile::Trivial => (
                generated_records(&centers, perspective, false),
                WeaponGridSource::NotApplicable,
            ),
        };
        let body = animation_stance_data_multipose_body(&poses, &sec2)?;
        Ok(WeaponStanceBuild {
            body,
            pose_roles,
            grid_source,
        })
    }
}

/// Builds one production weapon `AnimationStanceData` body without consulting an emitted target
/// file. Use [`WeaponStanceBuilder`] when producing multiple files.
pub fn build_weapon_stance_data(
    request: &WeaponStanceRequest<'_>,
    mod_meshes_root: &Path,
    base_meshes_root: &Path,
    base_stance_data_root: &Path,
) -> Result<WeaponStanceBuild, WeaponStanceBuildError> {
    let mut builder = WeaponStanceBuilder::for_targets(
        request.base_family_subgraphs,
        &[request.target],
        mod_meshes_root,
        base_meshes_root,
        base_stance_data_root,
    )?;
    builder.build(request.target)
}

fn collect_hkx(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    if let Ok(entries) = source_vfs::read_dir(dir) {
        for p in entries {
            if source_vfs::is_dir(&p) {
                collect_hkx(&p, depth + 1, out);
            } else if p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("hkx"))
            {
                out.push(p);
            }
        }
    }
}

pub fn find_creature_skeleton(race_disk: &Path) -> Option<PathBuf> {
    let p = race_disk.join("CharacterAssets").join("skeleton.hkx");
    source_vfs::is_file(&p).then_some(p).or_else(|| {
        // Case/name-tolerant fallback (BA2 extraction may lowercase the dir/file).
        source_vfs::read_dir(race_disk.join("CharacterAssets"))
            .ok()?
            .into_iter()
            .find_map(|p| {
                (source_vfs::is_file(&p)
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("skeleton.hkx")))
                .then_some(p)
            })
    })
}

/// Idle-clip preference score for a clip stem: `idle`==100, then idle+mt/stand, idle, stand,
/// ambush; 0 = not an idle candidate.
fn idle_score(stem: &str) -> i32 {
    let s = stem.to_ascii_lowercase();
    if s == "idle" {
        100
    } else if s.contains("idle") && (s.contains("mt") || s.contains("stand")) {
        90
    } else if s.contains("idle") {
        80
    } else if s.contains("stand") {
        50
    } else if s.contains("ambush") {
        30
    } else {
        0
    }
}

/// Ties go to the lexically last path.
fn best_idle_among(anims: Vec<PathBuf>) -> Option<PathBuf> {
    anims
        .into_iter()
        .filter_map(|p| {
            let st = p.file_stem()?.to_str()?.to_string();
            let sc = idle_score(&st);
            (sc > 0).then_some((sc, p))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
        .map(|(_, p)| p)
}

/// Finds the creature's representative idle/standing clip under `Animations\`, preferring an
/// `Idle`-named clip, then `stand`/`ambush`. Best-effort: the exact idle clip per subgraph is
/// unconfirmed for multi-clip graphs, but the standing pose is nearly constant across a creature's
/// subgraphs.
pub fn find_idle_clip(race_disk: &Path) -> Option<PathBuf> {
    let mut anims = Vec::new();
    collect_hkx(&race_disk.join("Animations"), 0, &mut anims);
    best_idle_among(anims)
}

/// Idle clip directly inside `dir` (non-recursive): a subgraph's SAPT self-leaf dir is searched in
/// isolation, so the base subgraph's `Animations\` dir picks its own `idle.hkx` and never leaks
/// into a nested `Injured\*\idle.hkx`.
fn best_idle_in_dir(dir: &Path) -> Option<PathBuf> {
    let files: Vec<PathBuf> = source_vfs::read_dir(dir)
        .ok()?
        .into_iter()
        .filter(|p| {
            source_vfs::is_file(&p)
                && p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("hkx"))
        })
        .collect();
    best_idle_among(files)
}

/// Resolves a subgraph's representative idle clip from its SAPT chain (self-first). Each chain dir
/// is searched non-recursively; the first chain entry that yields an idle-scored clip wins. The
/// same rule covers the base subgraph (its `sapt_chain[0]` is `...\Animations`).
pub fn resolve_subgraph_idle(meshes_root: &Path, sapt_chain: &[String]) -> Option<PathBuf> {
    for entry in sapt_chain {
        let rel = entry.trim_end_matches(['\r', '\n']).replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        if let Some(clip) = best_idle_in_dir(&meshes_root.join(rel)) {
            return Some(clip);
        }
    }
    None
}

/// Emits the creature stance body for a race directory (`Actors\<Race>` under meshes) from its
/// skeleton and representative idle clip; every subgraph shares the pose. `None` if the skeleton
/// or an idle clip cannot be found.
pub fn emit_stance_for_race(race_disk: &Path, head_tracking: bool) -> Option<Vec<u8>> {
    let skel = find_creature_skeleton(race_disk)?;
    let clip = find_idle_clip(race_disk)?;
    emit_stance_for_creature(&skel, &clip, head_tracking)
}

/// Emits the stance body for one subgraph from its own idle clip (SAPT self-leaf dir), since
/// injured-leg subgraphs stand in a distinct limp/crouch; falls back to the race-level idle.
pub fn emit_stance_for_subgraph(
    race_disk: &Path,
    meshes_root: &Path,
    sapt_chain: &[String],
    head_tracking: bool,
) -> Option<Vec<u8>> {
    let skel = find_creature_skeleton(race_disk)?;
    let clip =
        resolve_subgraph_idle(meshes_root, sapt_chain).or_else(|| find_idle_clip(race_disk))?;
    emit_stance_for_creature(&skel, &clip, head_tracking)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anim_text_data::bucket_files::StanceSec2Payload;

    #[test]
    fn memoized_role_samples_match_fresh_ones() {
        let bone_names: Vec<String> = ["Root", "Spine", "Head"].map(String::from).to_vec();
        let parent_indices = vec![-1, 0, 1];
        let skel = SkeletonRecord {
            name: String::new(),
            bone_count: 3,
            bone_names: bone_names.clone(),
            parent_indices: parent_indices.clone(),
            reference_pose: Vec::new(),
            lock_translation: Vec::new(),
            float_count: 0,
            float_slots: Vec::new(),
            reference_floats: Vec::new(),
            partition_names: Vec::new(),
        };
        let reference_local = [10.0, 20.0, 30.0]
            .map(|height| QsTransform { translation: [0.0, 0.0, height], ..QsTransform::IDENTITY })
            .to_vec();
        let pose_skel = PoseSkeleton { bone_names, parent_indices, reference_local };
        let bones = (2, 1, 0);
        let memo = RoleSamples::new();
        let first = sample_weapon_role(&skel, &pose_skel, None, bones, &memo).unwrap();
        assert_eq!(first.slots[2].1, [0.0, 0.0, 60.0]);
        assert_eq!(first, sample_weapon_role(&skel, &pose_skel, None, bones, &memo).unwrap());
        assert_eq!(first, sample_weapon_role(&skel, &pose_skel, None, bones, &RoleSamples::new()).unwrap());
        let missing = Path::new("missing/clip.hkx");
        for _ in 0..2 {
            assert!(matches!(
                sample_weapon_role(&skel, &pose_skel, Some(missing), bones, &memo),
                Err(WeaponStanceBuildError::PoseClipDecode(path)) if path == missing
            ));
        }
    }

    #[test]
    fn donor_prefilter_preserves_relaxed_contexts_and_perspective_normalization() {
        let key = StanceFormKey {
            plugin: "Fallout4.esm".into(),
            local: 1,
        };
        let target = WeaponSubgraphMetadata {
            race_family: WeaponRaceFamily {
                owner_race: key.clone(),
                sadd: None,
            },
            perspective: StancePerspective::ThirdPerson,
            sakd: vec![key.clone(), key.clone()],
            stkd: vec![key.clone()],
            core_behavior: "Actors/Character/Weapon.hkx".into(),
            sapt: vec!["Weapons/Target".into()],
            sraf: WeaponSraf {
                role: 0,
                perspective: 0,
            },
            id: 1,
        };
        let mut donor = target.clone();
        donor.id = 2;
        donor.perspective = StancePerspective::FirstPerson;
        assert!(metadata_may_supply_donor(&target, &donor));
        donor.stkd[0].local = 2;
        assert!(
            metadata_may_supply_donor(&target, &donor),
            "relaxed role context"
        );
        donor.stkd = target.stkd.clone();
        donor.sakd[1].local = 2;
        assert!(
            metadata_may_supply_donor(&target, &donor),
            "ordered context fallback"
        );
        donor.core_behavior = "unrelated.hkx".into();
        assert!(!metadata_may_supply_donor(&target, &donor));
        donor = target.clone();
        donor.id = 2;
        donor.race_family.owner_race.local = 2;
        assert!(!metadata_may_supply_donor(&target, &donor));
        let mut first_person = target.clone();
        first_person.perspective = StancePerspective::FirstPerson;
        first_person.sraf.perspective = 1;
        donor = first_person.clone();
        donor.id = 2;
        assert!(
            !metadata_may_supply_donor(&first_person, &donor),
            "first-person trivial grid"
        );
    }

    fn synthetic_roles(perspective: StancePerspective) -> Vec<PoseRoleProvenance> {
        let pose_count = match perspective {
            StancePerspective::FirstPerson => 2,
            StancePerspective::ThirdPerson => 6,
        };
        let mut roles = Vec::new();
        for pose_idx in 0..pose_count {
            for variant in 0..=1 {
                roles.push(PoseRoleProvenance {
                    pose_idx,
                    variant,
                    behavior: r"Actors\Character\Behaviors\WeaponBehavior.hkx".to_string(),
                    branch_ordinal: pose_idx,
                    branch_name: format!("branch-{pose_idx}"),
                    clip_generator: format!("clip-{pose_idx}"),
                    animation_leaf: format!("idle-{pose_idx}"),
                    effective_clip: None,
                    effective_sapt_index: Some(0),
                    effective_sapt_branch: Some("mod".to_string()),
                    source_clip: None,
                    source_sapt_index: Some(1),
                    source_sapt_branch: Some("base".to_string()),
                });
            }
        }
        roles
    }

    fn grid_donor(id: u64, roles: &[PoseRoleProvenance]) -> ResolvedDonor {
        let mut sec2 = Vec::new();
        for role in roles {
            for channel in channels_for_pose(role.pose_idx, StancePerspective::ThirdPerson) {
                let tag = stance_sec2_tag(role.pose_idx, role.variant, *channel);
                let center = (
                    [1.0, 0.0, 0.0, 0.0],
                    [
                        f32::from(role.pose_idx),
                        f32::from(role.variant),
                        f32::from(*channel),
                    ],
                );
                sec2.push(StanceSec2Record::grid(tag, center, vec![center; 35]));
            }
        }
        ResolvedDonor {
            id,
            sapt: Vec::new(),
            sources: roles
                .iter()
                .filter_map(PoseRoleProvenance::source_key)
                .collect(),
            data: AnimationStanceData {
                poses: Vec::new(),
                sec2,
            },
        }
    }

    fn synthetic_centers(
        perspective: StancePerspective,
    ) -> HashMap<(u8, u8), AimCenters> {
        let pose_count = match perspective {
            StancePerspective::FirstPerson => 2,
            StancePerspective::ThirdPerson => 6,
        };
        let mut centers = HashMap::new();
        for pose_idx in 0..pose_count {
            for variant in 0..=1 {
                centers.insert(
                    (pose_idx, variant),
                    AimCenters {
                        channels: [
                            ([1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
                            ([1.0, 0.0, 0.0, 0.0], [1.0, 0.0, 0.0]),
                            ([1.0, 0.0, 0.0, 0.0], [2.0, 0.0, 0.0]),
                        ],
                        pivot: [0.0, 0.0, 0.0],
                    },
                );
            }
        }
        centers
    }

    /// FO4's own player hunting-rifle record (`10262622012089634718.txt`, tag 0: the gun at the
    /// shoulder) against our grid of its centre turned about the pose's Spine2 (`Player\WPNIdleReady`):
    /// the edge cells' gun direction (+Y) and place. A mirrored yaw or a spine-centred grid would aim
    /// FNV guns, which never find a donor, to the right of the crosshair.
    #[test]
    fn procedural_grid_turns_the_gun_like_fo4s_own_cells() {
        let center = ([1.0, 0.002, -0.012, 0.01], [10.982, 19.757, 106.864]);
        let cells = procedural_aim_grid(center, [-0.4, 0.5, 81.0]);
        let direction = |q: [f32; 4]| {
            let forward = wxyz_rotate(q, [0.0, 1.0, 0.0]);
            (forward[0].atan2(forward[1]).to_degrees(), forward[2].asin().to_degrees())
        };
        for ((yaw, pitch), (gun_yaw, gun_pitch), place) in [
            ((-60, 0), (-59.7, 0.0), [-10.9, 21.0, 106.8]),
            ((60, 0), (60.2, 0.0), [22.3, -0.4, 106.8]),
            ((0, -60), (0.6, -59.9), [11.9, 33.3, 79.5]),
            ((0, 60), (-0.1, 59.8), [11.0, -12.9, 112.6]),
            ((-20, -30), (-21.1, -29.7), [2.6, 33.0, 93.8]),
        ] {
            let index = ((yaw + 60) / 20 * 5 + (pitch + 60) / 30) as usize;
            let (q, t) = cells[index];
            let (y, p) = direction(q);
            assert!((y - gun_yaw).abs() < 3.0 && (p - gun_pitch).abs() < 3.0, "cell {yaw},{pitch}: ours {y:.1},{p:.1}");
            let off = (0..3).map(|axis| (t[axis] - place[axis]).powi(2)).sum::<f32>().sqrt();
            assert!(off < 3.0, "cell {yaw},{pitch} sits {off:.1} units off FO4's");
        }
        assert_eq!(cells[17], center, "the neutral cell is the centre");
    }

    /// 3P aim records centre on the `Weapon` bone (channel 2 keeps the head slot), turned about
    /// Spine2; 1P keeps the first section's bind-relative slots.
    #[test]
    fn third_person_aim_records_centre_on_the_gun() {
        let names = ["Root", "Spine2", "Chest", "Neck", "Head", "Weapon"].map(String::from).to_vec();
        let parent_indices = vec![-1, 0, 1, 2, 3, 2];
        let offsets = [[0.0, 0.0, 0.0], [0.0, 1.0, 81.0], [0.0, 0.0, 10.0], [0.0, 0.0, 15.0], [0.0, 0.0, 10.0], [12.0, 20.0, 15.0]];
        let reference_local =
            offsets.map(|translation| QsTransform { translation, ..QsTransform::IDENTITY }).to_vec();
        let pose_skel = PoseSkeleton { bone_names: names.clone(), parent_indices: parent_indices.clone(), reference_local };
        let skel = SkeletonRecord {
            name: String::new(),
            bone_count: names.len(),
            bone_names: names,
            parent_indices,
            reference_pose: Vec::new(),
            lock_translation: Vec::new(),
            float_count: 0,
            float_slots: Vec::new(),
            reference_floats: Vec::new(),
            partition_names: Vec::new(),
        };
        let roles = synthetic_roles(StancePerspective::ThirdPerson);
        let (_, third) = build_weapon_first_section(&skel, &pose_skel, &roles, StancePerspective::ThirdPerson, &RoleSamples::new()).unwrap();
        let aim = third[&(0, 0)];
        let gun = ([1.0, 0.0, 0.0, 0.0], [12.0, 21.0, 106.0]);
        assert_eq!(aim.channels[0], gun);
        assert_eq!(aim.channels[1], gun);
        assert_eq!(aim.channels[2], ([1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 116.0]), "the head slot");
        assert_eq!(aim.pivot, [0.0, 1.0, 81.0]);
        let (_, first) = build_weapon_first_section(&skel, &pose_skel, &roles, StancePerspective::FirstPerson, &RoleSamples::new()).unwrap();
        assert_eq!(first[&(0, 0)].channels[0], ([1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 81.0]));
    }

    #[test]
    fn ambiguous_provenance_falls_back_only_affected_role_records() {
        let roles = synthetic_roles(StancePerspective::ThirdPerson);
        let donor = grid_donor(41, &roles);
        let mut conflicting = grid_donor(42, &roles[..1]);
        let conflicting_center = ([0.0, 1.0, 0.0, 0.0], [42.0, 0.0, 0.0]);
        conflicting.data.sec2[0] = StanceSec2Record::grid(
            conflicting.data.sec2[0].tag,
            conflicting_center,
            vec![conflicting_center; 35],
        );
        let mut unrelated = roles[0].source_key().unwrap();
        unrelated.pose_idx = 99;
        conflicting.sources.insert(unrelated);
        let donors = vec![donor, conflicting];
        let donor_refs: Vec<_> = donors.iter().collect();
        let DonorProfile::Grid { provenance, .. } = donor_profile(
            &roles,
            &[],
            &donor_refs,
            &[],
            &[],
            StancePerspective::ThirdPerson,
            &synthetic_centers(StancePerspective::ThirdPerson),
            None,
        ) else {
            panic!("expected mixed grid profile");
        };
        assert_eq!(provenance.donor_record_count, 25);
        assert_eq!(provenance.procedural_record_count, 3);
        assert_eq!(provenance.procedural_fallbacks.len(), 1);
        assert!(matches!(
            provenance.procedural_fallbacks[0].reason,
            ProceduralFallbackReason::AmbiguousDonor { .. }
        ));
    }

    #[test]
    fn equivalent_provenance_carriers_use_stable_lowest_donor_id() {
        let roles = synthetic_roles(StancePerspective::ThirdPerson);
        let donors = vec![grid_donor(42, &roles), grid_donor(41, &roles)];
        let donor_refs: Vec<_> = donors.iter().collect();
        let DonorProfile::Grid { provenance, .. } = donor_profile(
            &roles,
            &[],
            &donor_refs,
            &[],
            &[],
            StancePerspective::ThirdPerson,
            &synthetic_centers(StancePerspective::ThirdPerson),
            None,
        ) else {
            panic!("expected donor grid profile");
        };
        assert_eq!(provenance.donor_record_count, 28);
        assert_eq!(provenance.procedural_record_count, 0);
        assert!(
            provenance
                .donor_records
                .iter()
                .all(|selection| selection.donor_id == 41)
        );
    }

    #[test]
    fn missing_required_tag_falls_back_only_its_joint_channel_records() {
        let roles = synthetic_roles(StancePerspective::ThirdPerson);
        let mut donor = grid_donor(41, &roles);
        donor.data.sec2.pop();
        let DonorProfile::Grid {
            records,
            provenance,
        } = donor_profile(
            &roles,
            &[],
            &[&donor],
            &[],
            &[],
            StancePerspective::ThirdPerson,
            &synthetic_centers(StancePerspective::ThirdPerson),
            None,
        )
        else {
            panic!("expected mixed grid profile");
        };
        assert_eq!(provenance.donor_record_count, 26);
        assert_eq!(provenance.procedural_record_count, 2);
        assert_eq!(provenance.procedural_fallbacks.len(), 1);
        assert!(matches!(
            provenance.procedural_fallbacks[0].reason,
            ProceduralFallbackReason::MissingDonorTags { .. }
        ));
        for record in &records[26..] {
            let StanceSec2Payload::Grid { cells, .. } = &record.payload else {
                panic!("fallback records must be grids");
            };
            assert_eq!(cells.len(), 35);
            assert_eq!(cells[17], record.reference, "neutral cell is the center");
        }
    }
}
