//! Starfield animated weapon nodes -> FO4 weapon bones.
//!
//! Starfield clips move weapon parts through `.af` name-hash tracks on the receiver's top-level nodes; FO4 moves
//! them as `Weapon*` skeleton bones that the same-named weapon NIF nodes follow. [`sf_weapon_bone_plan`] re-parents
//! a node whose pose relative to another moving node never changes under it, so one bone drives the group; the NIF
//! and weapon-animation conversions must call it on the same receiver path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use havok_native::starfield_anim::af::{AfTarget, AfTrack, decode_af};
use havok_native::starfield_anim::rig::{RigData, parse_rig_bytes};

use crate::bone_edit::quat_util::{mat_to_quat, quat_conjugate, quat_multiply, quat_normalize, quat_to_matrix};
use crate::bone_edit::{Quat, Vec3};
use crate::model::{NifFile, NifValue};
use crate::operations::nif_file_ext::Transform;

const ROLES: [(&str, &str); 3] = [("magazine", "WeaponMagazine"), ("bolt", "WeaponBolt"), ("trigger", "WeaponTrigger")];
/// Spare `Weapon` children of FO4's 1P and 3P skeletons, in the order group leaders take them.
const SPARE_BONES: [&str; 5] = ["WeaponExtra1", "WeaponExtra2", "WeaponExtra3", "WeaponOptics1", "WeaponOptics2"];
const MAGAZINE: &str = "WeaponMagazine";
const MAGAZINE_CHILDREN: [&str; 5] =
    ["WeaponMagazineChild1", "WeaponMagazineChild2", "WeaponMagazineChild3", "WeaponMagazineChild4", "WeaponMagazineChild5"];
/// Rigid-motion tolerances: ~0.7 degrees (quaternion dot) and 2 mm, above `.af` key quantisation.
const ROTATION_DOT: f64 = 1.0 - 2e-5;
const TRANSLATION_METRES: f64 = 0.002;

/// A receiver node driven by a FO4 bone. `parent` is the node the bone hangs under (`None`: the weapon root).
#[derive(Debug, Clone, PartialEq)]
pub struct PartBone {
    pub node: String,
    pub bone: String,
    pub parent: Option<String>,
}

/// A node that moves rigidly with `leader`, re-parented under it at `rotation`/`translation`
/// (leader-local, Starfield metres).
#[derive(Debug, Clone, PartialEq)]
pub struct Follower {
    pub node: String,
    pub leader: String,
    pub rotation: Quat,
    pub translation: Vec3,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WeaponBonePlan {
    pub bones: Vec<PartBone>,
    pub followers: Vec<Follower>,
    /// Group leaders past FO4's weapon bones: they keep their Starfield name and no clip moves them.
    pub unbound: Vec<String>,
}

impl WeaponBonePlan {
    pub fn renames(&self) -> Vec<(String, String)> {
        self.bones.iter().map(|b| (b.node.clone(), b.bone.clone())).collect()
    }
}

/// Starfield's `.af` name hash: CRC-32 (reflected 0xEDB88320), zero init, no final xor
/// (`Trigger` = 0x48BAE9BF).
pub fn name_hash(name: &str) -> u32 {
    let mut crc = 0u32;
    for byte in name.bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc
}

/// The `.af` name hashes a receiver node may be keyed under (the NIF spells `TRIGGER`, clips hash `Trigger`).
pub fn part_hashes(node: &str) -> Vec<u32> {
    let mut capitalised = node.to_ascii_lowercase();
    capitalised[..1].make_ascii_uppercase();
    let mut hashes: Vec<u32> = [node.to_string(), node.to_ascii_lowercase(), capitalised].iter().map(|n| name_hash(n)).collect();
    hashes.dedup();
    hashes
}

fn name(nif: &NifFile, id: usize) -> Option<String> {
    match nif.get_block(id)?.get_field("Name") {
        Some(NifValue::String(name)) => Some(name.clone()),
        _ => None,
    }
}

pub(crate) fn receiver_children(nif: &NifFile, root: usize) -> Vec<usize> {
    match nif.get_block(root).and_then(|block| block.get_field("Children")) {
        Some(NifValue::Array(children)) => children
            .iter()
            .filter_map(|child| match child {
                NifValue::Ref(id) if *id >= 0 => Some(*id as usize),
                _ => None,
            })
            .filter(|id| nif.get_block(*id).is_some_and(|block| block.type_name == "NiNode"))
            .collect(),
        _ => Vec::new(),
    }
}

/// Top-level receiver nodes with their rest local (rotation, translation in metres).
fn receiver_nodes(nif: &NifFile, root: usize) -> Vec<(String, Quat, Vec3)> {
    receiver_children(nif, root)
        .into_iter()
        .filter_map(|id| {
            let local = Transform::from_block(nif.get_block(id)?);
            Some((name(nif, id)?, quat_normalize(mat_to_quat(&local.rotation)), local.translation))
        })
        .collect()
}

/// The weapon folder under `meshes/weapons` whose models an animation subfolder `weapon` plays on:
/// the folder named `weapon`, else the first starting with it, else the first containing it.
pub fn weapons_dir_for(weapons_root: &Path, weapon: &str) -> Option<PathBuf> {
    let weapon = weapon.to_ascii_lowercase();
    let mut dirs: Vec<(String, PathBuf)> = source_vfs::read_dir(weapons_root)
        .ok()?
        .into_iter()
        .filter(|p| source_vfs::is_dir(&p))
        .filter_map(|p| Some((p.file_name()?.to_string_lossy().to_ascii_lowercase(), p)))
        .filter(|(name, _)| name.contains(&weapon))
        .collect();
    dirs.sort_by(|(a, _), (b, _)| ((a != &weapon), !a.starts_with(&weapon), a.as_str()).cmp(&((b != &weapon), !b.starts_with(&weapon), b.as_str())));
    dirs.into_iter().next().map(|(_, path)| path)
}

fn weapon_folder(nif_path: &Path) -> Option<(PathBuf, String)> {
    nif_path.ancestors().find_map(|dir| {
        let weapons = dir.parent()?;
        weapons
            .file_name()?
            .to_str()?
            .eq_ignore_ascii_case("weapons")
            .then(|| Some((weapons.parent()?.to_path_buf(), dir.file_name()?.to_string_lossy().to_ascii_lowercase())))?
    })
}

fn third_person_grip(grip_1p: &str) -> String {
    match grip_1p {
        "gun/grippistol" | "gun/gripheavy" => grip_1p.to_string(),
        g if g.starts_with("gun/") => "gun/griprifle".into(),
        g => g.to_string(),
    }
}

/// Every Starfield clip folder whose clips can play on weapon folder `folder`, with its perspective:
/// the folders the converted set reads (`SfAnimSet::folders`) for each animation subfolder that plays on it.
fn clip_folders(meshes: &Path, folder: &str, animation: Option<&str>) -> Vec<(PathBuf, bool)> {
    let human = meshes.join("actors/human");
    let root_1p = human.join("_1stperson/animations");
    let root_3p = human.join("animations");
    let mut folders: Vec<(PathBuf, bool)> = Vec::new();
    let mut push = |path: PathBuf, first: bool| {
        if source_vfs::is_dir(&path) && !folders.contains(&(path.clone(), first)) {
            folders.push((path, first));
        }
    };
    for category in ["gun", "melee"] {
        let Ok(grips) = source_vfs::read_dir(root_1p.join(category)) else { continue };
        for grip in grips.into_iter().filter(|p| source_vfs::is_dir(&p)) {
            let grip_dir = grip.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            let Ok(weapons) = source_vfs::read_dir(&grip) else { continue };
            for weapon in weapons.into_iter().filter(|p| source_vfs::is_dir(&p)) {
                let weapon_name = weapon.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
                let plays_here = animation.is_some_and(|a| a.eq_ignore_ascii_case(&weapon_name))
                    || weapons_dir_for(&meshes.join("weapons"), &weapon_name)
                        .and_then(|dir| dir.file_name().map(|n| n.to_string_lossy().eq_ignore_ascii_case(folder)))
                        .unwrap_or(false);
                if !plays_here {
                    continue;
                }
                push(root_1p.join(category).join("common"), true);
                push(grip.clone(), true);
                push(weapon.clone(), true);
                let grip_3p = root_3p.join(third_person_grip(&format!("{category}/{grip_dir}")));
                push(root_3p.join("common"), false);
                push(grip_3p.join("player"), false);
                push(grip_3p.clone(), false);
                for own in [grip_3p.join(&weapon_name), grip_3p.join(&grip_dir).join(&weapon_name)] {
                    push(own.join("player"), false);
                    push(own, false);
                }
            }
        }
    }
    folders
}

struct PartClip {
    frames: u16,
    tracks: Vec<AfTrack>,
}

fn load_rig(meshes: &Path, first_person: bool) -> Option<RigData> {
    let path = meshes.join(if first_person { "actors/human/_1stperson/characterassets/skeleton.rig" } else { "actors/human/characterassets/skeleton.rig" });
    parse_rig_bytes(&source_vfs::read(path).ok()?).ok()
}

type Cache<K, V> = Mutex<HashMap<K, Arc<OnceLock<V>>>>;

fn cached<K: std::hash::Hash + Eq, V: Clone>(cache: &Cache<K, V>, key: K, init: impl FnOnce() -> V) -> V {
    let cell = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entry(key).or_default().clone();
    cell.get_or_init(init).clone()
}

/// One clip's part tracks (`None`: no name-hash tracks or unreadable), decoded once per run.
fn part_clip(meshes: &Path, path: &Path, first_person: bool) -> Option<Arc<PartClip>> {
    static RIGS: OnceLock<Cache<(PathBuf, bool), Option<Arc<RigData>>>> = OnceLock::new();
    static CLIPS: OnceLock<Cache<PathBuf, Option<Arc<PartClip>>>> = OnceLock::new();
    cached(CLIPS.get_or_init(Default::default), path.to_path_buf(), || {
        let rig = cached(RIGS.get_or_init(Default::default), (meshes.to_path_buf(), first_person), || load_rig(meshes, first_person).map(Arc::new))?;
        let clip = decode_af(&source_vfs::read(path).ok()?, &rig).ok()?;
        let tracks: Vec<AfTrack> = clip.tracks.into_iter().filter(|t| matches!(t.target, AfTarget::NameHash(_))).collect();
        (!tracks.is_empty()).then(|| Arc::new(PartClip { frames: clip.frame_count.max(1), tracks }))
    })
}

fn folder_clips(meshes: &Path, folder: &str, animation: Option<&str>) -> Vec<Arc<PartClip>> {
    let mut clips = Vec::new();
    for (dir, first) in clip_folders(meshes, folder, animation) {
        let Ok(entries) = source_vfs::read_dir(&dir) else { continue };
        let mut paths: Vec<PathBuf> =
            entries.into_iter().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("af"))).collect();
        paths.sort();
        clips.extend(paths.iter().filter_map(|path| part_clip(meshes, path, first)));
    }
    clips
}

#[derive(Clone, Copy)]
struct Pose {
    rotation: Quat,
    translation: Vec3,
}

fn rotate(q: Quat, v: Vec3) -> Vec3 {
    let m = quat_to_matrix(q);
    std::array::from_fn(|r| m[r][0] * v[0] + m[r][1] * v[1] + m[r][2] * v[2])
}

fn relative(parent: Pose, child: Pose) -> Pose {
    let inverse = quat_conjugate(parent.rotation);
    Pose {
        rotation: quat_normalize(quat_multiply(inverse, child.rotation)),
        translation: rotate(inverse, std::array::from_fn(|i| child.translation[i] - parent.translation[i])),
    }
}

fn same(a: Pose, b: Pose) -> bool {
    let dot: f64 = (0..4).map(|i| a.rotation[i] * b.rotation[i]).sum();
    let distance: f64 = (0..3).map(|i| (a.translation[i] - b.translation[i]).powi(2)).sum::<f64>().sqrt();
    dot.abs() >= ROTATION_DOT && distance <= TRANSLATION_METRES
}

/// Every sampled pose of `node` (rest local + key, as the converted clips compose it).
fn samples<C: std::ops::Deref<Target = PartClip>>(clips: &[C], hashes: &[u32], rest: Pose) -> Vec<Pose> {
    let mut poses = Vec::new();
    for clip in clips {
        let track = clip.tracks.iter().find(|t| matches!(t.target, AfTarget::NameHash(h) if hashes.contains(&h)));
        for frame in 0..clip.frames {
            let (rotation, offset) = track.map_or((None, None), |t| (t.rotation_at(frame), t.translation_at(frame)));
            poses.push(Pose {
                rotation: rotation.map_or(rest.rotation, |k| quat_normalize(quat_multiply(rest.rotation, k.map(f64::from)))),
                translation: std::array::from_fn(|i| rest.translation[i] + offset.map_or(0.0, |o| f64::from(o[i]))),
            });
        }
    }
    poses
}

fn role_of(node: &str) -> Option<&'static str> {
    ROLES.iter().find(|(role, _)| node.eq_ignore_ascii_case(role)).map(|(_, bone)| *bone)
}

/// The bone plan for the receiver rooted at `root`. `source` is the NIF's path under the extracted Starfield
/// `meshes/weapons/<folder>/`; its clips decide which nodes move (without clips only the three named roles
/// map). `animation` is the subfolder the records play when the folder is not named for it.
pub fn sf_weapon_bone_plan(nif: &NifFile, root: usize, source: Option<&Path>, animation: Option<&str>) -> WeaponBonePlan {
    let nodes = receiver_nodes(nif, root);
    let clips = source.and_then(weapon_folder).map(|(meshes, folder)| folder_clips(&meshes, &folder, animation)).unwrap_or_default();
    plan_from_clips(&nodes, &clips)
}

fn plan_from_clips<C: std::ops::Deref<Target = PartClip>>(nodes: &[(String, Quat, Vec3)], clips: &[C]) -> WeaponBonePlan {
    let mut plan = WeaponBonePlan::default();
    // Roles first, then the other nodes in NIF order: earlier nodes lead their groups.
    let roles: Vec<usize> = ROLES.iter().filter_map(|(role, _)| nodes.iter().position(|(n, ..)| n.eq_ignore_ascii_case(role))).collect();
    let order: Vec<usize> = roles.iter().copied().chain((0..nodes.len()).filter(|i| !roles.contains(i))).collect();
    let poses: Vec<Vec<Pose>> = nodes.iter().map(|(node, rotation, translation)| samples(clips, &part_hashes(node), Pose { rotation: *rotation, translation: *translation })).collect();
    let rest = |i: usize| Pose { rotation: nodes[i].1, translation: nodes[i].2 };
    let moving = |i: usize| poses[i].iter().any(|p| !same(*p, rest(i)));
    let mut leaders: Vec<usize> = Vec::new();
    for &i in &order {
        let (node, ..) = &nodes[i];
        let role = role_of(node);
        if role.is_none() && (node.eq_ignore_ascii_case("ProjectileNode") || !moving(i)) {
            continue;
        }
        let leader = leaders.iter().copied().filter(|_| !poses[i].is_empty()).find(|&l| {
            let first = relative(poses[l][0], poses[i][0]);
            poses[l].iter().zip(&poses[i]).all(|(a, b)| same(relative(*a, *b), first))
        });
        match (role, leader) {
            (None, Some(l)) => {
                let local = relative(poses[l][0], poses[i][0]);
                plan.followers.push(Follower { node: node.clone(), leader: nodes[l].0.clone(), rotation: local.rotation, translation: local.translation });
            }
            _ => leaders.push(i),
        }
    }
    let mut free: Vec<&str> = SPARE_BONES.to_vec();
    free.extend(ROLES.iter().map(|(_, bone)| *bone).filter(|bone| !leaders.iter().any(|&l| role_of(&nodes[l].0) == Some(bone))));
    let mut free = free.into_iter();
    let mut children = MAGAZINE_CHILDREN.iter();
    for &l in &leaders {
        let node = nodes[l].0.clone();
        if let Some(bone) = role_of(&node) {
            plan.bones.push(PartBone { node, bone: bone.into(), parent: None });
        } else if let Some(bone) = free.next() {
            plan.bones.push(PartBone { node, bone: bone.into(), parent: None });
        } else if let (Some(magazine), Some(bone)) = (plan.bones.iter().find(|b| b.bone == MAGAZINE).map(|b| b.node.clone()), children.next()) {
            plan.bones.push(PartBone { node, bone: (*bone).into(), parent: Some(magazine) });
        } else {
            plan.unbound.push(node);
        }
    }
    plan
}

pub fn renamed<'a>(map: &'a [(String, String)], node: &str) -> Option<&'a str> {
    map.iter().find(|(from, _)| from.eq_ignore_ascii_case(node)).map(|(_, to)| to.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use havok_native::starfield_anim::af::AfKey;

    const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];

    fn node(name: &str, x: f64) -> (String, Quat, Vec3) {
        (name.to_string(), IDENTITY, [x, 0.0, 0.0])
    }

    fn track(name: &str, keys: &[(u16, [f32; 4], [f32; 3])]) -> AfTrack {
        AfTrack {
            target: AfTarget::NameHash(name_hash(name)),
            rotations: keys.iter().map(|(frame, value, _)| AfKey { frame: *frame, value: *value }).collect(),
            translations: keys.iter().map(|(frame, _, value)| AfKey { frame: *frame, value: *value }).collect(),
            scalars: Vec::new(),
            priorities: Vec::new(),
        }
    }

    fn spin(angle: f32) -> [f32; 4] {
        [0.0, (angle / 2.0).sin(), 0.0, (angle / 2.0).cos()]
    }

    #[test]
    fn name_hash_matches_starfield_weapon_part_tracks() {
        assert_eq!(name_hash("Trigger"), 0x48BA_E9BF);
        assert_eq!(name_hash("Magazine"), 0xABD8_92DB);
        assert_eq!(name_hash("Bolt"), 0xECB6_8D25);
    }

    #[test]
    fn rigid_followers_share_their_leaders_bone_and_static_nodes_take_none() {
        let nodes = [node("ProjectileNode", 0.0), node("Magazine", 0.1), node("TRIGGER", 0.0), node("MiscA", 0.2), node("MiscA01", 0.3), node("MiscB", 0.4), node("Body", 0.0)];
        // MiscA and MiscA01 spin together about the same axis; MiscB slides on its own.
        let clips = [Arc::new(PartClip {
            frames: 2,
            tracks: vec![
                track("MiscA", &[(0, spin(0.0), [0.0; 3]), (1, spin(1.0), [0.0; 3])]),
                track("MiscA01", &[(0, spin(0.0), [0.0; 3]), (1, spin(1.0), [0.1 * (1.0f32.cos() - 1.0), 0.0, -0.1 * 1.0f32.sin()])]),
                track("MiscB", &[(0, IDENTITY.map(|c| c as f32), [0.0; 3]), (1, IDENTITY.map(|c| c as f32), [0.0, 0.05, 0.0])]),
            ],
        })];
        let plan = plan_from_clips(&nodes, &clips);
        let bones: Vec<_> = plan.bones.iter().map(|b| (b.node.as_str(), b.bone.as_str())).collect();
        assert_eq!(bones, [("Magazine", "WeaponMagazine"), ("TRIGGER", "WeaponTrigger"), ("MiscA", "WeaponExtra1"), ("MiscB", "WeaponExtra2")]);
        assert_eq!(plan.followers.len(), 1);
        assert_eq!((plan.followers[0].node.as_str(), plan.followers[0].leader.as_str()), ("MiscA01", "MiscA"));
        assert!((plan.followers[0].translation[0] - 0.1).abs() < 1e-6);
        assert!(plan.unbound.is_empty());
        assert_eq!(renamed(&plan.renames(), "trigger"), Some("WeaponTrigger"));
        assert_eq!(renamed(&plan.renames(), "ProjectileNode"), None);
    }

    #[test]
    fn leaders_fill_spare_bones_then_unused_roles_then_magazine_children() {
        let names: Vec<String> = (0..14).map(|i| format!("MiscA{i:02}")).collect();
        let mut nodes = vec![node("Magazine", 0.0)];
        nodes.extend(names.iter().map(|n| node(n, 0.0)));
        let tracks = names.iter().enumerate().map(|(i, n)| track(n, &[(0, [0.0, 0.0, 0.0, 1.0], [0.0; 3]), (1, [0.0, 0.0, 0.0, 1.0], [0.01 * (i as f32 + 1.0), 0.0, 0.0]), (2, [0.0, 0.0, 0.0, 1.0], [0.0, 0.01 * (i as f32 + 1.0), 0.0])])).collect();
        let plan = plan_from_clips(&nodes, &[Arc::new(PartClip { frames: 3, tracks })]);
        let bones: Vec<_> = plan.bones.iter().map(|b| b.bone.as_str()).collect();
        assert_eq!(
            bones,
            [
                "WeaponMagazine", "WeaponExtra1", "WeaponExtra2", "WeaponExtra3", "WeaponOptics1", "WeaponOptics2", "WeaponBolt", "WeaponTrigger",
                "WeaponMagazineChild1", "WeaponMagazineChild2", "WeaponMagazineChild3", "WeaponMagazineChild4", "WeaponMagazineChild5"
            ]
        );
        assert_eq!(plan.bones[8].parent.as_deref(), Some("Magazine"));
        assert_eq!(plan.unbound, ["MiscA12", "MiscA13"]);
    }
}
