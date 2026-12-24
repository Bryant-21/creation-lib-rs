//! Retargeting between FO4 actor skeletons (human, super mutant, power armor), on world-space poses.
//!
//! A mapped bone takes its source bone's world rotation change from the source rest pose onto the
//! target bone's rest orientation, so bones whose axes differ between rigs still turn the same way.
//! Positions come from the target's own bone lengths plus the source's animated translation scaled
//! by the bone's length ratio; the root (root motion) scales by leg length. Feet are then pinned to
//! the scaled source contacts and the support hand to the weapon. Hand-held props keep the source
//! orientation and hand offset, as `preserve_weapon_attachments` does in the conversion pipeline.
//!
//! `Retargeter::calibrated` measures changes from a matching pose pair (say each actor's own rifle
//! idle) instead of the rest poses, so the target keeps its own stance. The weapon and both hands are
//! placed on the chest (`from_chest`), then the arms reach: a hand on the weapon is held as the
//! target's pose holds it, plus the source hand's change on it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::animation::ik::two_bone::{TwoBoneParams, solve_two_bone};
use crate::animation::parsers::SkeletonRecord;
use crate::animation::pose::{
    QsTransform, quat_conjugate, quat_from_axis_angle, quat_mul, quat_normalize, quat_rotate, vec3_add, vec3_cross,
    vec3_dot, vec3_len, vec3_normalize, vec3_scale, vec3_sub,
};

const FO4_MAPS: [&str; 3] = [
    include_str!("../../embedded/translation_maps/fo4_human_supermutant.yaml"),
    include_str!("../../embedded/translation_maps/fo4_human_powerarmor.yaml"),
    include_str!("../../embedded/translation_maps/fo4_supermutant_powerarmor.yaml"),
];

pub const FO4_ACTORS: [&str; 3] = ["human", "supermutant", "powerarmor"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grip {
    pub chain: [String; 3],
    pub weapon: String,
    /// The arm whose hand carries `weapon`: also held on it in a calibrated retarget.
    #[serde(default)]
    pub weapon_hand: Option<[String; 3]>,
}

/// Bone map from `actors[0]` to `actors[1]`. Chains and attachments name source bones.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoneMap {
    pub actors: [String; 2],
    #[serde(default)]
    pub legs: Vec<[String; 3]>,
    pub grip: Option<Grip>,
    #[serde(default)]
    pub attachments: Vec<String>,
    /// `[source, target]` bone name pairs.
    pub bones: Vec<[String; 2]>,
}

impl BoneMap {
    pub fn from_yaml(text: &str) -> Result<BoneMap, String> {
        serde_saphyr::from_str(text).map_err(|e| format!("bone map: {e}"))
    }

    pub fn to_yaml(&self) -> Result<String, String> {
        serde_saphyr::to_string(self).map_err(|e| format!("bone map: {e}"))
    }

    fn reversed(self) -> BoneMap {
        let to_b: HashMap<&str, &str> = self.bones.iter().map(|[a, b]| (a.as_str(), b.as_str())).collect();
        let tr = |name: &String| to_b.get(name.as_str()).map_or_else(|| name.clone(), |b| b.to_string());
        BoneMap {
            actors: [self.actors[1].clone(), self.actors[0].clone()],
            legs: self.legs.iter().map(|chain| chain.each_ref().map(tr)).collect(),
            grip: self.grip.as_ref().map(|g| Grip {
                chain: g.chain.each_ref().map(tr),
                weapon: tr(&g.weapon),
                weapon_hand: g.weapon_hand.as_ref().map(|c| c.each_ref().map(tr)),
            }),
            attachments: self.attachments.iter().map(tr).collect(),
            bones: self.bones.iter().map(|[a, b]| [b.clone(), a.clone()]).collect(),
        }
    }
}

pub fn fo4_bone_map(from: &str, to: &str) -> Result<BoneMap, String> {
    for text in FO4_MAPS {
        let map: BoneMap = serde_saphyr::from_str(text).map_err(|e| format!("embedded bone map: {e}"))?;
        if map.actors == [from, to] {
            return Ok(map);
        }
        if map.actors == [to, from] {
            return Ok(map.reversed());
        }
    }
    Err(format!("no FO4 bone map from {from} to {to} (actors: {})", FO4_ACTORS.join(", ")))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Attach {
    None,
    /// Prop bone: source world rotation, source offset from the (target) hand.
    Root,
    /// Under a prop bone: source local transform.
    Child,
}

#[derive(Debug, Clone)]
struct Limb {
    chain: [usize; 3],
    source_end: usize,
    source_mid: usize,
    source_root: usize,
}

#[derive(Debug, Clone)]
pub struct Retargeter {
    source_parents: Vec<i32>,
    target_parents: Vec<i32>,
    source_rest: Vec<QsTransform>,
    source_rest_local: Vec<QsTransform>,
    target_rest: Vec<QsTransform>,
    target_rest_local: Vec<QsTransform>,
    /// Per source bone whose direct parent drives nothing: its nearest mapped ancestor and the rest
    /// offset from it, so motion carried by the unmapped bones in between is not lost.
    source_bridge: Vec<Option<(Option<usize>, QsTransform)>>,
    /// Per target bone, the source bone driving it.
    driver: Vec<Option<usize>>,
    attach: Vec<Attach>,
    length_scale: Vec<f32>,
    leg_scale: f32,
    legs: Vec<Limb>,
    /// Support-hand chain (source end = source hand), target weapon, source weapon.
    grip: Option<(Limb, usize, usize)>,
    calibrated: bool,
    /// Calibrated only: the weapon hand's chain, and the (source, target) chest the weapon and the hands
    /// are placed on.
    weapon_hand: Option<Limb>,
    chest: Option<(usize, usize)>,
    /// Calibrated: the weapon's extra offset on the target chest once it has left its pose (`with_clearance`).
    clearance: [f32; 3],
    /// Calibrated: radians each arm's elbow swings out once it has left its pose (`with_elbow_out`).
    elbow_out: f32,
}

fn rest_local(skeleton: &SkeletonRecord) -> Vec<QsTransform> {
    skeleton
        .reference_pose
        .iter()
        .map(|p| QsTransform { translation: p.t, rotation: p.q, scale: [1.0; 3] })
        .collect()
}

fn forward_kinematics(local: &[QsTransform], parents: &[i32]) -> Vec<QsTransform> {
    let mut world: Vec<QsTransform> = Vec::with_capacity(local.len());
    for (bone, transform) in local.iter().enumerate() {
        let pose = match usize::try_from(parents[bone]) {
            Ok(parent) => QsTransform::compose(&world[parent], transform),
            Err(_) => transform.clone(),
        };
        world.push(pose);
    }
    world
}

fn relative(parent: &QsTransform, child: &QsTransform) -> QsTransform {
    let inverse = quat_conjugate(&parent.rotation);
    QsTransform {
        translation: quat_rotate(&inverse, &vec3_sub(&child.translation, &parent.translation)),
        rotation: quat_normalize(&quat_mul(&inverse, &child.rotation)),
        scale: [1.0; 3],
    }
}

/// How far a bone that `moved` (on the chest) has left its calibration pose: 0 within 4 units, 1 at
/// `farthest` (16 at least), smooth between. `farthest` is the clip's own reach: a fixed 16 ended the
/// blend halfway along a long reload move.
fn leaving(moved: &[f32; 3], farthest: f32) -> f32 {
    let k = ((vec3_len(moved) - 4.0) / (farthest.max(16.0) - 4.0)).clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

fn nlerp(a: &[f32; 4], b: &[f32; 4], t: f32) -> [f32; 4] {
    let sign = if a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>() < 0.0 { -1.0 } else { 1.0 };
    quat_normalize(&std::array::from_fn(|i| a[i] + (sign * b[i] - a[i]) * t))
}

impl Retargeter {
    pub fn new(source: &SkeletonRecord, target: &SkeletonRecord, map: &BoneMap) -> Result<Retargeter, String> {
        Retargeter::build(source, target, map, None)
    }

    /// `source_pose` and `target_pose` are a matching pair: each bone's local transform, in skeleton order.
    pub fn calibrated(
        source: &SkeletonRecord,
        target: &SkeletonRecord,
        map: &BoneMap,
        source_pose: &[QsTransform],
        target_pose: &[QsTransform],
    ) -> Result<Retargeter, String> {
        if source_pose.len() != source.bone_count || target_pose.len() != target.bone_count {
            return Err(format!(
                "calibration poses have {} and {} bones, the skeletons {} and {}",
                source_pose.len(),
                target_pose.len(),
                source.bone_count,
                target.bone_count
            ));
        }
        Retargeter::build(source, target, map, Some((source_pose, target_pose)))
    }

    fn build(
        source: &SkeletonRecord,
        target: &SkeletonRecord,
        map: &BoneMap,
        poses: Option<(&[QsTransform], &[QsTransform])>,
    ) -> Result<Retargeter, String> {
        for skeleton in [source, target] {
            if skeleton.parent_indices.iter().enumerate().any(|(i, p)| *p >= i as i32) {
                return Err(format!("skeleton {} lists a child before its parent", skeleton.name));
            }
        }
        let find = |skeleton: &SkeletonRecord, name: &str| {
            skeleton
                .bone_names
                .iter()
                .position(|n| n == name)
                .ok_or_else(|| format!("bone map names {name}, which skeleton {} lacks", skeleton.name))
        };
        let mut driver = vec![None; target.bone_count];
        let mut target_of = HashMap::new();
        for [s, t] in &map.bones {
            let (s, t) = (find(source, s)?, find(target, t)?);
            if driver[t].replace(s).is_some() {
                return Err(format!("bone map drives {} twice", target.bone_names[t]));
            }
            target_of.insert(s, t);
        }
        let mapped = |name: &str| {
            let s = find(source, name)?;
            target_of.get(&s).map(|t| (s, *t)).ok_or_else(|| format!("bone map does not map {name}"))
        };
        let limb = |chain: &[String; 3]| -> Result<Limb, String> {
            let ends = [mapped(&chain[0])?, mapped(&chain[1])?, mapped(&chain[2])?];
            Ok(Limb { chain: ends.map(|(_, t)| t), source_end: ends[2].0, source_mid: ends[1].0, source_root: ends[0].0 })
        };

        let (source_rest_local, target_rest_local) = match poses {
            Some((s, t)) => (s.to_vec(), t.to_vec()),
            None => (rest_local(source), rest_local(target)),
        };
        let source_rest = forward_kinematics(&source_rest_local, &source.parent_indices);
        let target_rest = forward_kinematics(&target_rest_local, &target.parent_indices);

        let legs = map.legs.iter().map(limb).collect::<Result<Vec<_>, _>>()?;
        // Leg length from the skeletons' own rest poses: a crouched calibration pose is not a shorter leg.
        let (source_hips, target_hips) = (
            forward_kinematics(&rest_local(source), &source.parent_indices),
            forward_kinematics(&rest_local(target), &target.parent_indices),
        );
        let mut hip_ratios = Vec::new();
        for (chain, leg) in map.legs.iter().zip(&legs) {
            hip_ratios.push(target_hips[leg.chain[0]].translation[2] / source_hips[find(source, &chain[0])?].translation[2]);
        }
        let leg_scale = if hip_ratios.is_empty() { 1.0 } else { hip_ratios.iter().sum::<f32>() / hip_ratios.len() as f32 };

        let mut attach = vec![Attach::None; target.bone_count];
        for name in &map.attachments {
            attach[mapped(name)?.1] = Attach::Root;
        }
        for bone in 0..target.bone_count {
            if let Ok(parent) = usize::try_from(target.parent_indices[bone])
                && attach[parent] != Attach::None
                && driver[bone].is_some()
            {
                attach[bone] = Attach::Child;
            }
        }

        let source_bridge: Vec<Option<(Option<usize>, QsTransform)>> = (0..source.bone_count)
            .map(|s| {
                let unmapped = |p: usize| !target_of.contains_key(&p);
                let parent = usize::try_from(source.parent_indices[s]).ok().filter(|p| unmapped(*p))?;
                let mut anchor = usize::try_from(source.parent_indices[parent]).ok();
                while let Some(a) = anchor.filter(|a| unmapped(*a)) {
                    anchor = usize::try_from(source.parent_indices[a]).ok();
                }
                let offset = anchor.map_or_else(|| source_rest[s].clone(), |a| relative(&source_rest[a], &source_rest[s]));
                Some((anchor, offset))
            })
            .collect();

        let length_scale = (0..target.bone_count)
            .map(|t| {
                let Some(s) = driver[t] else { return leg_scale };
                let source_offset = source_bridge[s].as_ref().map_or(&source_rest_local[s], |(_, offset)| offset);
                let (lt, ls) = (vec3_len(&target_rest_local[t].translation), vec3_len(&source_offset.translation));
                if lt > 0.5 && ls > 0.5 { lt / ls } else { leg_scale }
            })
            .collect();

        let grip = match &map.grip {
            Some(g) => Some((limb(&g.chain)?, mapped(&g.weapon)?.1, mapped(&g.weapon)?.0)),
            None => None,
        };
        let (mut weapon_hand, mut chest) = (None, None);
        if let (Some(_), Some(g), Some((support, _, _))) = (poses, &map.grip, &grip) {
            weapon_hand = g.weapon_hand.as_ref().map(limb).transpose()?;
            // The support arm's upper arm hangs off its collarbone, which hangs off the chest.
            let up = |k: &SkeletonRecord, bone: usize| usize::try_from(k.parent_indices[bone]).ok();
            let source_upper = find(source, &g.chain[0])?;
            chest = up(source, source_upper)
                .and_then(|c| up(source, c))
                .zip(up(target, support.chain[0]).and_then(|c| up(target, c)));
        }

        Ok(Retargeter {
            source_parents: source.parent_indices.clone(),
            target_parents: target.parent_indices.clone(),
            source_rest,
            source_rest_local,
            target_rest,
            target_rest_local,
            source_bridge,
            driver,
            attach,
            length_scale,
            leg_scale,
            legs,
            grip,
            calibrated: poses.is_some(),
            weapon_hand,
            chest,
            clearance: [0.0; 3],
            elbow_out: 0.0,
        })
    }

    /// Target-height / source-height of the hips: the scale of root motion and foot placement.
    pub fn leg_scale(&self) -> f32 {
        self.leg_scale
    }

    /// Calibrated: the weapon held `forward` units further out in front of the target's chest and `right`
    /// units to its right once it has left its pose (the same 4 to 16 unit blend as `from_chest`), with
    /// the hands that hold it. For bodies that stand out further than the source's, e.g. power armor's
    /// chest plate.
    pub fn with_clearance(mut self, right: f32, forward: f32) -> Retargeter {
        if let Some((_, tc)) = self.chest {
            // Actors face +Y, their right +X.
            let along = |axis: [f32; 3]| quat_rotate(&quat_conjugate(&self.target_rest[tc].rotation), &axis);
            self.clearance = vec3_add(&vec3_scale(&along([1.0, 0.0, 0.0]), right), &vec3_scale(&along([0.0, 1.0, 0.0]), forward));
        }
        self
    }

    /// Calibrated: each arm's elbow swung `degrees` further out around the shoulder-to-hand line once it
    /// has left its pose (the same blend as `elbow_pole`), never past straight out from the chest. For
    /// arms bulkier than the source's, e.g. power armor.
    pub fn with_elbow_out(mut self, degrees: f32) -> Retargeter {
        self.elbow_out = degrees.to_radians();
        self
    }

    /// Source world poses (one per frame, source skeleton order) to target world poses. `pin` holds
    /// foot contacts and the weapon grip; leave it off for additive clips.
    pub fn retarget(&self, frames: &[Vec<QsTransform>], pin: bool) -> Vec<Vec<QsTransform>> {
        let farthest = self.farthest(frames);
        frames.iter().map(|frame| self.retarget_frame(frame, pin, &farthest)).collect()
    }

    /// Calibrated: the farthest each source bone gets on the chest from its calibration pose in
    /// `frames` (see `leaving`); empty when not calibrated.
    fn farthest(&self, frames: &[Vec<QsTransform>]) -> Vec<f32> {
        let Some((sc, _)) = self.chest else { return Vec::new() };
        let mut farthest = vec![0.0f32; self.source_rest.len()];
        for frame in frames {
            for (s, far) in farthest.iter_mut().enumerate() {
                let now = relative(&frame[sc], &frame[s]).translation;
                let was = relative(&self.source_rest[sc], &self.source_rest[s]).translation;
                *far = far.max(vec3_len(&vec3_sub(&now, &was)));
            }
        }
        farthest
    }

    /// Calibrated: where the source bone `s` sits on the source chest, as a target world point for `t`.
    /// Near its place in the pose pair it is the target pose's place, moved as the source moved (scaled
    /// by leg length). From 4 units away to the farthest the clip takes it, it blends to the source place
    /// itself, scaled: a reload's loading pose is a place on the body, not an offset from each actor's
    /// own idle.
    fn from_chest(&self, source: &[QsTransform], world: &[QsTransform], s: usize, t: usize, farthest: &[f32]) -> [f32; 3] {
        let (sc, tc) = self.chest.unwrap_or_default();
        let now = relative(&source[sc], &source[s]).translation;
        let was = relative(&self.source_rest[sc], &self.source_rest[s]).translation;
        let to = relative(&self.target_rest[tc], &self.target_rest[t]).translation;
        let moved = vec3_sub(&now, &was);
        let k = leaving(&moved, farthest.get(s).copied().unwrap_or(0.0));
        let calibrated = vec3_add(&to, &vec3_scale(&moved, self.leg_scale));
        let local = vec3_add(&calibrated, &vec3_scale(&vec3_sub(&vec3_scale(&now, self.leg_scale), &calibrated), k));
        let local = if self.grip.as_ref().is_some_and(|g| g.1 == t) { vec3_add(&local, &vec3_scale(&self.clearance, k)) } else { local };
        vec3_add(&world[tc].translation, &quat_rotate(&world[tc].rotation, &local))
    }

    /// Calibrated: the target pose's world rotation for `t`, turned (in the chest's frame) as the
    /// source bone `s` turned from its pose.
    fn chest_rotation(&self, source: &[QsTransform], world: &[QsTransform], s: usize, t: usize) -> [f32; 4] {
        let (sc, tc) = self.chest.unwrap_or_default();
        let now = relative(&source[sc], &source[s]).rotation;
        let was = relative(&self.source_rest[sc], &self.source_rest[s]).rotation;
        let to = relative(&self.target_rest[tc], &self.target_rest[t]).rotation;
        quat_normalize(&quat_mul(&world[tc].rotation, &quat_mul(&quat_mul(&now, &quat_conjugate(&was)), &to)))
    }

    fn retarget_frame(&self, source: &[QsTransform], pin: bool, farthest: &[f32]) -> Vec<QsTransform> {
        let mut world: Vec<QsTransform> = Vec::with_capacity(self.target_parents.len());
        for t in 0..self.target_parents.len() {
            let parent = usize::try_from(self.target_parents[t]).ok().map(|p| world[p].clone());
            let at_rest = match &parent {
                Some(p) => QsTransform::compose(p, &self.target_rest_local[t]),
                None => self.target_rest_local[t].clone(),
            };
            let Some(s) = self.driver[t] else {
                world.push(at_rest);
                continue;
            };
            let source_parent = usize::try_from(self.source_parents[s]).map_or(QsTransform::IDENTITY, |p| source[p].clone());
            let pose = match self.attach[t] {
                Attach::Root if self.chest.is_some() && self.grip.as_ref().is_some_and(|g| g.1 == t) => QsTransform {
                    translation: self.from_chest(source, &world, s, t, farthest),
                    rotation: self.chest_rotation(source, &world, s, t),
                    scale: [1.0; 3],
                },
                Attach::Root => QsTransform {
                    translation: vec3_add(
                        &parent.as_ref().map_or([0.0; 3], |p| p.translation),
                        &vec3_sub(&source[s].translation, &source_parent.translation),
                    ),
                    rotation: source[s].rotation,
                    scale: [1.0; 3],
                },
                Attach::Child => QsTransform::compose(parent.as_ref().unwrap_or(&QsTransform::IDENTITY), &relative(&source_parent, &source[s])),
                Attach::None => {
                    let rest_delta = quat_mul(&source[s].rotation, &quat_conjugate(&self.source_rest[s].rotation));
                    let unmoved = match &self.source_bridge[s] {
                        Some((anchor, offset)) => {
                            QsTransform::compose(&anchor.map_or(QsTransform::IDENTITY, |a| source[a].clone()), offset).translation
                        }
                        None => QsTransform::compose(&source_parent, &self.source_rest_local[s]).translation,
                    };
                    let moved = vec3_scale(&vec3_sub(&source[s].translation, &unmoved), self.length_scale[t]);
                    QsTransform {
                        translation: vec3_add(&at_rest.translation, &moved),
                        rotation: quat_normalize(&quat_mul(&rest_delta, &self.target_rest[t].rotation)),
                        scale: [1.0; 3],
                    }
                }
            };
            world.push(pose);
        }
        if pin {
            self.pin_feet(source, &mut world);
            self.pin_grip(source, &mut world, farthest);
        }
        world
    }

    fn pin_feet(&self, source: &[QsTransform], world: &mut [QsTransform]) {
        for leg in &self.legs {
            let foot = &source[leg.source_end];
            let lift = foot.translation[2] - self.source_rest[leg.source_end].translation[2];
            // Full contact up to 2 units above the rest height, released by 6 (a swing foot clears that).
            let weight = ((6.0 - lift) / 4.0).clamp(0.0, 1.0);
            if weight <= 0.0 {
                continue;
            }
            let end = leg.chain[2];
            let goal = if self.calibrated {
                // The target pose's own stance, moved as the source foot moved from its pose.
                let moved = vec3_scale(&vec3_sub(&foot.translation, &self.source_rest[leg.source_end].translation), self.leg_scale);
                vec3_add(&self.target_rest[end].translation, &moved)
            } else {
                [foot.translation[0] * self.leg_scale, foot.translation[1] * self.leg_scale, self.target_rest[end].translation[2] + lift * self.leg_scale]
            };
            let keep = world[end].rotation;
            self.solve_limb(world, leg.chain, goal, keep, weight, None);
        }
    }

    /// The target pose's hand-on-weapon transform, moved as the source hand moved on the weapon from
    /// its pose (same weapon, so weapon-space distances carry over unscaled) and turned as it turned
    /// in its own frame.
    fn calibrated_hold(&self, source: &[QsTransform], arm: &Limb, weapon: usize, source_weapon: usize) -> QsTransform {
        let now = relative(&source[source_weapon], &source[arm.source_end]);
        let was = relative(&self.source_rest[source_weapon], &self.source_rest[arm.source_end]);
        let to = relative(&self.target_rest[weapon], &self.target_rest[arm.chain[2]]);
        QsTransform {
            translation: vec3_add(&to.translation, &vec3_sub(&now.translation, &was.translation)),
            rotation: quat_normalize(&quat_mul(&to.rotation, &quat_mul(&quat_conjugate(&was.rotation), &now.rotation))),
            scale: [1.0; 3],
        }
    }

    fn pin_grip(&self, source: &[QsTransform], world: &mut [QsTransform], farthest: &[f32]) {
        let Some((arm, weapon, source_weapon)) = &self.grip else { return };
        if self.chest.is_none() {
            self.hold_weapon(source, world, arm, *weapon, *source_weapon);
            return;
        }
        if let Some(hand) = &self.weapon_hand {
            // The weapon hangs off this hand but was placed on its own: it goes back after the arm moves.
            let kept: Vec<(usize, QsTransform)> = self.subtree(*weapon).into_iter().map(|i| (i, world[i].clone())).collect();
            self.reach(source, world, hand, *weapon, *source_weapon, farthest);
            for (i, transform) in kept {
                world[i] = transform;
            }
        }
        self.reach(source, world, arm, *weapon, *source_weapon, farthest);
    }

    fn hold_weapon(&self, source: &[QsTransform], world: &mut [QsTransform], arm: &Limb, weapon: usize, source_weapon: usize) {
        let hold = relative(&source[source_weapon], &source[arm.source_end]);
        // A foregrip sits within ~30 units of the Weapon bone; farther away the hand is off the weapon.
        let weight = ((45.0 - vec3_len(&hold.translation)) / 15.0).clamp(0.0, 1.0);
        if weight <= 0.0 {
            return;
        }
        let goal = QsTransform::compose(&world[weapon], &hold);
        let end_rotation = nlerp(&world[arm.chain[2]].rotation, &goal.rotation, weight);
        self.solve_limb(world, arm.chain, goal.translation, end_rotation, weight, None);
    }

    /// Calibrated: copying world rotations onto an arm posed differently can send the hand anywhere
    /// (behind the back), so each arm reaches instead. On the weapon (within 30 units of the Weapon bone,
    /// none past 45) the hand goes where the target pose holds it, moved as the source hand moved on it;
    /// off it, where the source hand is on the body (`from_chest`). The elbow points as the source's.
    fn reach(&self, source: &[QsTransform], world: &mut [QsTransform], arm: &Limb, weapon: usize, source_weapon: usize, farthest: &[f32]) {
        let now = relative(&source[source_weapon], &source[arm.source_end]);
        let on = ((45.0 - vec3_len(&now.translation)) / 15.0).clamp(0.0, 1.0);
        let held = QsTransform::compose(&world[weapon], &self.calibrated_hold(source, arm, weapon, source_weapon));
        let free = self.from_chest(source, world, arm.source_end, arm.chain[2], farthest);
        let goal = vec3_add(&free, &vec3_scale(&vec3_sub(&held.translation, &free), on));
        let end_rotation = nlerp(&self.chest_rotation(source, world, arm.source_end, arm.chain[2]), &held.rotation, on);
        let pole = self.elbow_pole(source, world, arm, goal, farthest);
        self.solve_limb(world, arm.chain, goal, end_rotation, 1.0, Some(pole));
    }

    /// Calibrated: the point `reach` bends the elbow toward. Near the pose pair it is the target pose's
    /// elbow moved as the source's moved (`from_chest`); as the source elbow leaves its pose it blends to
    /// the source elbow's offset from its own shoulder, turned with the chests, off the target shoulder.
    /// The source elbow's place on the chest would turn the elbow out or up on a rig whose shoulder sits
    /// lower (power armor's).
    fn elbow_pole(&self, source: &[QsTransform], world: &[QsTransform], arm: &Limb, goal: [f32; 3], farthest: &[f32]) -> [f32; 3] {
        let near = self.from_chest(source, world, arm.source_mid, arm.chain[1], farthest);
        let (sc, tc) = self.chest.unwrap_or_default();
        let now = relative(&source[sc], &source[arm.source_mid]).translation;
        let was = relative(&self.source_rest[sc], &self.source_rest[arm.source_mid]).translation;
        let k = leaving(&vec3_sub(&now, &was), farthest.get(arm.source_mid).copied().unwrap_or(0.0));
        let turn = quat_mul(
            &quat_mul(&world[tc].rotation, &quat_conjugate(&self.target_rest[tc].rotation)),
            &quat_mul(&self.source_rest[sc].rotation, &quat_conjugate(&source[sc].rotation)),
        );
        let offset = vec3_scale(&vec3_sub(&source[arm.source_mid].translation, &source[arm.source_root].translation), self.leg_scale);
        let shoulder = world[arm.chain[0]].translation;
        let far = vec3_add(&shoulder, &quat_rotate(&turn, &offset));
        let axis = vec3_normalize(&vec3_sub(&goal, &shoulder));
        let square = |v: [f32; 3]| vec3_sub(&v, &vec3_scale(&axis, vec3_dot(&v, &axis)));
        // Turns from near to far about the shoulder-to-hand line, not along a straight line: when the bend
        // directions are far apart around the line, a straight line passes close to it and the elbow whips
        // round. Both ends stay as they were.
        let (from, to) = (square(vec3_sub(&near, &shoulder)), square(vec3_sub(&far, &shoulder)));
        let pole = if vec3_len(&from) < 1e-3 || vec3_len(&to) < 1e-3 {
            vec3_add(&near, &vec3_scale(&vec3_sub(&far, &near), k))
        } else {
            let between = vec3_dot(&axis, &vec3_cross(&from, &to)).atan2(vec3_dot(&from, &to));
            let length = vec3_len(&from) + (vec3_len(&to) - vec3_len(&from)) * k;
            let along = vec3_dot(&vec3_sub(&near, &shoulder), &axis) + vec3_dot(&vec3_sub(&far, &near), &axis) * k;
            let bend = vec3_scale(&vec3_normalize(&quat_rotate(&quat_from_axis_angle(&axis, between * k), &from)), length);
            vec3_add(&shoulder, &vec3_add(&bend, &vec3_scale(&axis, along)))
        };
        if self.elbow_out == 0.0 {
            return pole;
        }
        let (bend, out) = (square(vec3_sub(&pole, &shoulder)), square(vec3_sub(&shoulder, &world[tc].translation)));
        let across = vec3_dot(&axis, &vec3_cross(&bend, &out));
        let between = across.abs().atan2(vec3_dot(&bend, &out));
        let swing = quat_from_axis_angle(&axis, (self.elbow_out * k).min(between).copysign(across));
        vec3_add(&shoulder, &quat_rotate(&swing, &vec3_sub(&pole, &shoulder)))
    }

    fn subtree(&self, bone: usize) -> Vec<usize> {
        let mut inside = vec![false; self.target_parents.len()];
        (bone..inside.len())
            .filter(|&i| {
                inside[i] = i == bone || usize::try_from(self.target_parents[i]).is_ok_and(|p| inside[p]);
                inside[i]
            })
            .collect()
    }

    /// `pole`: a world point the middle joint bends toward; by default it keeps its current bend.
    fn solve_limb(&self, world: &mut [QsTransform], [a, b, c]: [usize; 3], goal: [f32; 3], end_rotation: [f32; 4], gain: f32, pole: Option<[f32; 3]>) {
        let (root, mid, end) = (world[a].translation, world[b].translation, world[c].translation);
        let pole_ws = pole.unwrap_or_else(|| {
            let axis = vec3_normalize(&vec3_sub(&end, &root));
            let bend = vec3_sub(&mid, &vec3_add(&root, &vec3_scale(&axis, vec3_dot(&vec3_sub(&mid, &root), &axis))));
            // A straight limb has no bend plane; fall back to the character's forward (knees bend forward).
            let pole_offset =
                if vec3_len(&bend) > 0.5 { bend } else { vec3_scale(&quat_rotate(&world[0].rotation, &[0.0, 1.0, 0.0]), 10.0) };
            vec3_add(&mid, &pole_offset)
        });
        let ik = solve_two_bone(&world[a].rotation, &world[b].rotation, &TwoBoneParams { root_ws: root, mid_ws: mid, end_ws: end, target_ws: goal, pole_ws, gain });
        self.set_world_rotation(world, a, ik.root_new_rot_ws);
        self.set_world_rotation(world, b, ik.mid_new_rot_ws);
        self.set_world_rotation(world, c, end_rotation);
    }

    /// Turns `bone` to `rotation` (world), carrying its subtree around the bone's position.
    fn set_world_rotation(&self, world: &mut [QsTransform], bone: usize, rotation: [f32; 4]) {
        let delta = quat_normalize(&quat_mul(&rotation, &quat_conjugate(&world[bone].rotation)));
        let pivot = world[bone].translation;
        let mut inside = vec![false; world.len()];
        for i in bone..world.len() {
            inside[i] = i == bone || usize::try_from(self.target_parents[i]).is_ok_and(|p| inside[p]);
            if inside[i] {
                world[i].rotation = quat_normalize(&quat_mul(&delta, &world[i].rotation));
                world[i].translation = vec3_add(&pivot, &quat_rotate(&delta, &vec3_sub(&world[i].translation, &pivot)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::parsers::BonePose;

    fn skeleton(name: &str, names: &[&str], parents: &[i32], offsets: &[[f32; 3]]) -> SkeletonRecord {
        SkeletonRecord {
            name: name.into(),
            bone_count: names.len(),
            bone_names: names.iter().map(|s| s.to_string()).collect(),
            parent_indices: parents.to_vec(),
            reference_pose: offsets.iter().map(|t| BonePose { t: *t, q: [0.0, 0.0, 0.0, 1.0], s: [1.0; 3] }).collect(),
            lock_translation: vec![false; names.len()],
            float_count: 0,
            float_slots: Vec::new(),
            reference_floats: Vec::new(),
            partition_names: Vec::new(),
        }
    }

    fn map(pairs: &[(&str, &str)]) -> BoneMap {
        BoneMap {
            actors: ["a".into(), "b".into()],
            legs: Vec::new(),
            grip: None,
            attachments: Vec::new(),
            bones: pairs.iter().map(|(a, b)| [a.to_string(), b.to_string()]).collect(),
        }
    }

    #[test]
    fn same_skeleton_round_trips_and_taller_target_scales_root_motion() {
        let short = skeleton("s", &["Root", "Spine", "Head"], &[-1, 0, 1], &[[0.0; 3], [0.0, 0.0, 10.0], [0.0, 0.0, 5.0]]);
        let turned = QsTransform { translation: [3.0, 4.0, 10.0], rotation: [0.0, 0.0, 0.38268343, 0.9238795], scale: [1.0; 3] };
        let frame = vec![
            QsTransform { translation: [3.0, 4.0, 0.0], ..QsTransform::IDENTITY },
            turned.clone(),
            QsTransform::compose(&turned, &QsTransform { translation: [0.0, 0.0, 5.0], ..QsTransform::IDENTITY }),
        ];
        let pairs = [("Root", "Root"), ("Spine", "Spine"), ("Head", "Head")];
        let same = Retargeter::new(&short, &short, &map(&pairs)).unwrap();
        let out = same.retarget(std::slice::from_ref(&frame), false);
        for (a, b) in frame.iter().zip(&out[0]) {
            assert!(vec3_len(&vec3_sub(&a.translation, &b.translation)) < 1e-4, "{a:?} vs {b:?}");
        }

        let mut bone_map = map(&pairs);
        bone_map.legs = vec![["Spine".into(), "Spine".into(), "Head".into()]];
        let tall = skeleton("t", &["Root", "Spine", "Head"], &[-1, 0, 1], &[[0.0; 3], [0.0, 0.0, 20.0], [0.0, 0.0, 5.0]]);
        let scaled = Retargeter::new(&short, &tall, &bone_map).unwrap();
        assert!((scaled.leg_scale() - 2.0).abs() < 1e-6);
        let out = scaled.retarget(&[frame], false);
        assert!(vec3_len(&vec3_sub(&out[0][0].translation, &[6.0, 8.0, 0.0])) < 1e-4, "{:?}", out[0][0]);
    }

    /// A mid bone with no counterpart (COM) must not swallow the motion it carries.
    #[test]
    fn motion_on_an_unmapped_parent_reaches_the_mapped_child() {
        let source = skeleton("s", &["Root", "COM", "Pelvis"], &[-1, 0, 1], &[[0.0; 3], [0.0, 0.0, 50.0], [0.0; 3]]);
        let target = skeleton("t", &["Root", "Pelvis"], &[-1, 0], &[[0.0; 3], [0.0, 0.0, 50.0]]);
        let bob = |z: f32| QsTransform { translation: [0.0, 0.0, z], ..QsTransform::IDENTITY };
        let frame = vec![QsTransform::IDENTITY, bob(45.0), bob(45.0)];
        let out = Retargeter::new(&source, &target, &map(&[("Root", "Root"), ("Pelvis", "Pelvis")])).unwrap().retarget(&[frame], false);
        assert!((out[0][1].translation[2] - 45.0).abs() < 1e-4, "{:?}", out[0][1]);
    }

    /// Calibrated, the source pose comes out as the target pose (each rig keeps its own stance), and a
    /// turn of the source spine from its pose turns the target spine by the same amount from its own.
    #[test]
    fn a_pose_pair_maps_onto_itself_and_carries_changes_from_it() {
        let rig = skeleton("s", &["Root", "Spine", "Head"], &[-1, 0, 1], &[[0.0; 3], [0.0, 0.0, 10.0], [0.0, 0.0, 5.0]]);
        let bent = |z: f32, angle: f32| {
            let half = angle.to_radians() / 2.0;
            vec![
                QsTransform::IDENTITY,
                QsTransform { translation: [0.0, 0.0, z], rotation: [half.sin(), 0.0, 0.0, half.cos()], scale: [1.0; 3] },
                QsTransform { translation: [0.0, 0.0, 5.0], ..QsTransform::IDENTITY },
            ]
        };
        let (crouch, upright) = (bent(8.0, 30.0), bent(10.0, -5.0));
        let pairs = [("Root", "Root"), ("Spine", "Spine"), ("Head", "Head")];
        let calibrated = Retargeter::calibrated(&rig, &rig, &map(&pairs), &crouch, &upright).unwrap();
        let world = |local: &[QsTransform]| forward_kinematics(local, &rig.parent_indices);
        let out = calibrated.retarget(&[world(&crouch), world(&bent(8.0, 50.0))], false);
        for (pose, expected) in out.iter().zip([world(&upright), world(&bent(10.0, 15.0))]) {
            for (a, b) in pose.iter().zip(&expected) {
                assert!(vec3_len(&vec3_sub(&a.translation, &b.translation)) < 1e-3, "{a:?} vs {b:?}");
                assert!(a.rotation.iter().zip(b.rotation).all(|(x, y)| (x - y).abs() < 1e-4), "{a:?} vs {b:?}");
            }
        }
        assert!(Retargeter::calibrated(&rig, &rig, &map(&pairs), &crouch[..2], &upright).is_err());
    }

    /// Calibrated onto a rig whose shoulder sits lower on the chest: a loading arm's elbow points down and
    /// out as the source's does, not toward the source elbow's place on the chest, and the pose itself
    /// keeps the target's own elbow.
    #[test]
    fn calibrated_elbow_points_as_the_source_from_a_lower_shoulder() {
        let names = ["Root", "Chest", "Collar", "Upper", "Fore", "Hand", "Weapon"];
        let parents = [-1, 0, 1, 2, 3, 4, 0];
        let rig = |shoulder_up: f32| {
            let offsets = [[0.0; 3], [0.0, 0.0, 100.0], [6.0, 0.0, shoulder_up], [4.0, 0.0, 0.0], [0.0, -2.0, -14.0], [0.0, 4.0, -14.0], [0.0, 300.0, 0.0]];
            skeleton("r", &names, &parents, &offsets)
        };
        let (source, target) = (rig(10.0), rig(-4.0));
        let mut bone_map = map(&names.map(|n| (n, n)));
        bone_map.grip = Some(Grip { chain: ["Upper".into(), "Fore".into(), "Hand".into()], weapon: "Weapon".into(), weapon_hand: None });
        let pose = |k: &SkeletonRecord| rest_local(k);
        let retargeter = Retargeter::calibrated(&source, &target, &bone_map, &pose(&source), &pose(&target)).unwrap();
        let (shoulder, hand) = ([10.0, 0.0, 110.0], [2.0, 20.0, 104.0]);
        let axis = vec3_normalize(&vec3_sub(&hand, &shoulder));
        let flat = |v: [f32; 3]| vec3_normalize(&vec3_sub(&v, &vec3_scale(&axis, vec3_dot(&v, &axis))));
        let (down, out) = (flat([0.0, 0.0, -1.0]), flat([1.0, 0.0, 0.0]));
        let half = vec3_len(&vec3_sub(&hand, &shoulder)) / 2.0;
        let bend = vec3_add(&vec3_scale(&down, 40f32.to_radians().cos()), &vec3_scale(&out, 40f32.to_radians().sin()));
        let elbow = vec3_add(&vec3_scale(&vec3_add(&shoulder, &hand), 0.5), &vec3_scale(&bend, (14.0f32 * 14.0 - half * half).sqrt()));
        let mut loading = forward_kinematics(&pose(&source), &source.parent_indices);
        loading[4].translation = elbow;
        loading[5].translation = hand;
        let at = |world: &[QsTransform]| {
            let (s, e, h) = (world[3].translation, world[4].translation, world[5].translation);
            let axis = vec3_normalize(&vec3_sub(&h, &s));
            let v = vec3_sub(&e, &s);
            let perp = vec3_normalize(&vec3_sub(&v, &vec3_scale(&axis, vec3_dot(&v, &axis))));
            let down = vec3_normalize(&vec3_sub(&[0.0, 0.0, -1.0], &vec3_scale(&axis, -axis[2])));
            vec3_dot(&perp, &down).clamp(-1.0, 1.0).acos().to_degrees()
        };
        let out = retargeter.retarget(&[forward_kinematics(&pose(&source), &source.parent_indices), loading], true);
        let target_rest = forward_kinematics(&pose(&target), &target.parent_indices);
        assert!(vec3_len(&vec3_sub(&out[0][4].translation, &target_rest[4].translation)) < 1e-2, "{:?}", out[0][4]);
        assert!(at(&out[1]) < 55.0, "target elbow {} degrees from down", at(&out[1]));
    }

    /// A target pose holding the weapon 20 units lower than the source's: the target's weapon makes up
    /// that offset over the whole move to the loading place, never rising past where it ends.
    #[test]
    fn calibrated_weapon_makes_up_the_pose_offset_over_the_whole_move() {
        let names = ["Root", "Chest", "Collar", "Upper", "Fore", "Hand", "Weapon"];
        let parents = [-1, 0, 1, 2, 3, 4, 0];
        let offsets = [[0.0; 3], [0.0, 0.0, 100.0], [6.0, 0.0, 10.0], [4.0, 0.0, 0.0], [0.0, -2.0, -14.0], [0.0, 4.0, -14.0], [0.0, 20.0, 100.0]];
        let rig = skeleton("r", &names, &parents, &offsets);
        let mut bone_map = map(&names.map(|n| (n, n)));
        bone_map.attachments = vec!["Weapon".into()];
        bone_map.grip = Some(Grip { chain: ["Upper".into(), "Fore".into(), "Hand".into()], weapon: "Weapon".into(), weapon_hand: None });
        let pose = rest_local(&rig);
        let mut low = pose.clone();
        low[6].translation[2] -= 20.0;
        let retargeter = Retargeter::calibrated(&rig, &rig, &bone_map, &pose, &low).unwrap();
        let rest = forward_kinematics(&pose, &rig.parent_indices);
        let frames: Vec<Vec<QsTransform>> = (0..=15)
            .map(|i| {
                let k = i as f32 / 15.0;
                let s = k * k * (3.0 - 2.0 * k);
                let mut frame = rest.clone();
                frame[6].translation = vec3_add(&rest[6].translation, &[-30.0 * s, 0.0, -8.0 * s]);
                frame
            })
            .collect();
        let heights: Vec<f32> = retargeter.retarget(&frames, true).iter().map(|f| f[6].translation[2]).collect();
        let end = heights[15];
        assert!((end - (rest[6].translation[2] - 8.0)).abs() < 1e-3, "loading place {end}");
        let peak = heights.iter().copied().fold(f32::MIN, f32::max);
        assert!(peak - end < 0.5, "rose {} past its loading height: {heights:?}", peak - end);
    }

    /// Swung out, a loading arm's elbow turns toward the chest's outside around the shoulder-to-hand
    /// line by the angle asked (never past straight out), the hand stays on its goal, and the pose
    /// itself is untouched.
    #[test]
    fn calibrated_elbow_out_swings_the_elbow_away_from_the_chest_once_it_leaves_the_pose() {
        let names = ["Root", "Chest", "Collar", "Upper", "Fore", "Hand", "Weapon"];
        let parents = [-1, 0, 1, 2, 3, 4, 0];
        let offsets = [[0.0; 3], [0.0, 0.0, 100.0], [6.0, 0.0, 10.0], [4.0, 0.0, 0.0], [0.0, -2.0, -14.0], [0.0, 4.0, -14.0], [0.0, 20.0, 100.0]];
        let rig = skeleton("r", &names, &parents, &offsets);
        let mut bone_map = map(&names.map(|n| (n, n)));
        bone_map.attachments = vec!["Weapon".into()];
        bone_map.grip = Some(Grip { chain: ["Upper".into(), "Fore".into(), "Hand".into()], weapon: "Weapon".into(), weapon_hand: None });
        let pose = rest_local(&rig);
        let plain = Retargeter::calibrated(&rig, &rig, &bone_map, &pose, &pose).unwrap();
        let swung = plain.clone().with_elbow_out(30.0);
        let rest = forward_kinematics(&pose, &rig.parent_indices);
        let mut loading = rest.clone();
        loading[6].translation = [0.0, 90.0, 100.0];
        loading[5].translation = [0.0, 22.0, 100.0];
        loading[4].translation = [5.0, 16.0, 92.0];
        let frames = [rest, loading];
        let (a, b) = (plain.retarget(&frames, true), swung.retarget(&frames, true));
        assert!(vec3_len(&vec3_sub(&b[0][4].translation, &a[0][4].translation)) < 1e-4);
        assert!(vec3_len(&vec3_sub(&b[1][5].translation, &a[1][5].translation)) < 1e-2, "hand moved");
        let axis = vec3_normalize(&vec3_sub(&b[1][5].translation, &b[1][3].translation));
        let square = |v: [f32; 3]| vec3_normalize(&vec3_sub(&v, &vec3_scale(&axis, vec3_dot(&v, &axis))));
        let (was, now) = (square(vec3_sub(&a[1][4].translation, &a[1][3].translation)), square(vec3_sub(&b[1][4].translation, &b[1][3].translation)));
        let turned = vec3_dot(&was, &now).clamp(-1.0, 1.0).acos().to_degrees();
        assert!((turned - 30.0).abs() < 2.0, "turned {turned}");
        assert!(now[0] > was[0], "toward +X, the chest's outside on this arm: {was:?} -> {now:?}");
    }

}
