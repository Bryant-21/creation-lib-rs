use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::model::{NifBlock, NifFile, NifValue};
use crate::sf_mesh::SfMeshData;
use crate::skeleton_repose::{
    BindMatrix, local_of, mat4_affine_inverse, mat4_mul, node_order_and_parents, set_local,
};
use crate::skin::bone_remap::{SkeletonMap, VertexInfluences};

const HAVOK_SCALE: f64 = 69.99125;

/// The point in human model space that Starfield suits and packs are modelled around, metres.
const SUIT_ORIGIN: [f64; 3] = [0.0, -0.001816, 1.63227];

/// Male then female. Only the FO4 target's perspective is offered: torso binds fit the other
/// perspective's rigs about as well.
const THIRD_PERSON_RIGS: &[&str] = &["characterassets/skeleton.rig", "characterassets/female/skeleton.rig"];
const FIRST_PERSON_RIGS: &[&str] =
    &["_1stperson/characterassets/skeleton.rig", "_1stperson/characterassets/female/skeleton.rig"];

/// `HumanBodyPartData` (Fallout4.esm 017AD4) geometry segment per part node; everything else is the
/// torso (segment 3). Segment 0 is the eye/headtracking part and holds no geometry.
const BODY_SEGMENTS: &[(&str, u32)] =
    &[("neck", 1), ("rarm_upperarm", 2), ("larm_upperarm", 4), ("rleg_thigh", 5), ("lleg_thigh", 6)];
const TORSO_SEGMENT: u32 = 3;

/// Lowercase bone -> (rig world, SF-model -> FO4-model segment delta), metres.
struct HumanRig {
    name: String,
    rig: crate::sf_bone_map::SfHumanRig,
    bones: HashMap<String, (BindMatrix, BindMatrix)>,
    /// Facial and eye bone (lowercase) -> world in the rig's `skeleton_facebones.nif`, metres.
    face: HashMap<String, BindMatrix>,
}

/// No rig carries these; FaceGen parts and `*_facebones` hats bind them.
fn face_bone(name: &str) -> bool {
    name.starts_with("faceBone_") || name.eq_ignore_ascii_case("L_Eye") || name.eq_ignore_ascii_case("R_Eye")
}

/// Reads `skeleton_facebones.nif` beside a 3rd-person rig; 1st-person rigs have none.
fn face_bones(path: &Path) -> Result<HashMap<String, BindMatrix>, String> {
    if !source_vfs::is_file(&path) {
        return Ok(HashMap::new());
    }
    let nif = NifFile::load(path.to_path_buf()).map_err(|error| format!("Starfield face skeleton {}: {error}", path.display()))?;
    Ok(crate::skeleton_repose::skeleton_world_by_name(&nif)
        .into_iter()
        .filter(|(name, _)| name.starts_with("facebone_") || name == "l_eye" || name == "r_eye")
        .collect())
}

/// Height on the skeleton-fitted Starfield body, the same place's height on FO4's, the Starfield body's [inner leg, outer x,
/// back y, front y] there and how far FO4's surface lies from each. FO4 units.
type ProfileRow = (f32, f32, [f32; 4], [f32; 4]);

/// The two games' hip and spine joints sit at different places in the body: fitted by joints alone, Starfield's seat and
/// crotch end 5 to 10 units under FO4's, on a narrower torso. Measured between `naked_m`/`naked_f` and `malebody`/`femalebody`.
const MALE_PROFILE: &[ProfileRow] = &[
    (0.0, 0.0, [0.0; 4], [0.0; 4]),
    (30.0, 30.0, [7.6, 15.3, -8.2, 0.8], [0.0, 0.0, 0.0, 0.0]),
    (36.0, 36.0, [6.4, 14.2, -6.1, 3.6], [0.0, 0.5, -0.3, 0.0]),
    (42.0, 43.4, [4.3, 13.6, -4.8, 5.0], [0.0, 1.3, -0.8, 0.0]),
    (48.0, 50.8, [2.8, 13.1, -5.2, 6.4], [-0.3, 2.0, -1.3, -0.4]),
    (52.0, 55.8, [1.4, 13.1, -5.3, 6.9], [-0.1, 2.0, -0.8, -0.7]),
    (55.0, 59.5, [0.0, 12.9, -8.5, 7.8], [0.0, 1.6, 0.4, -0.9]),
    (57.0, 63.9, [0.0, 12.8, -9.0, 8.4], [0.0, 1.2, 0.2, -0.5]),
    (60.0, 69.8, [0.0, 12.6, -9.1, 8.4], [0.0, 0.8, -1.0, -0.1]),
    (63.0, 71.9, [0.0, 12.3, -8.3, 8.5], [0.0, 0.9, -2.0, 0.1]),
    (67.0, 74.6, [0.0, 11.1, -6.7, 8.7], [0.0, 1.3, -2.7, 0.3]),
    (72.0, 78.1, [0.0, 10.5, -5.9, 9.2], [0.0, 1.2, -2.2, 0.1]),
    (77.0, 81.5, [0.0, 10.3, -5.1, 9.5], [0.0, 0.9, -1.3, 0.0]),
    (82.0, 86.0, [0.0, 10.0, -5.0, 9.6], [0.0, 1.0, -1.1, 0.1]),
    (88.0, 91.3, [0.0, 10.0, -6.4, 9.5], [0.0, 1.7, -1.7, 0.2]),
    (94.0, 96.7, [0.0, 10.2, -7.9, 9.6], [0.0, 1.8, -2.1, 0.0]),
    (100.0, 102.0, [0.0, 7.7, -9.4, 8.6], [0.0, 0.8, -1.8, -0.2]),
    (104.0, 105.2, [0.0, 5.4, -9.5, 7.8], [0.0, 0.0, -1.6, -0.3]),
    (110.0, 110.0, [0.0, 10.0, -9.0, 5.0], [0.0; 4]),
];
const FEMALE_PROFILE: &[ProfileRow] = &[
    (0.0, 0.0, [0.0; 4], [0.0; 4]),
    (30.0, 30.0, [7.4, 15.5, -7.6, 1.4], [0.0, 0.0, 0.0, 0.0]),
    (36.0, 36.0, [6.1, 14.3, -5.5, 3.5], [0.0, 0.0, -2.3, 0.0]),
    (42.0, 43.6, [4.4, 13.5, -4.3, 5.4], [0.0, 0.8, -1.9, 0.0]),
    (48.0, 51.2, [3.3, 13.0, -5.0, 6.4], [0.1, 1.9, -1.7, -1.0]),
    (52.0, 56.2, [1.8, 12.9, -5.8, 7.2], [0.6, 2.3, -1.1, -1.2]),
    (55.0, 60.0, [0.0, 12.9, -8.4, 7.5], [0.0, 2.3, -0.1, -1.5]),
    (57.0, 63.2, [0.0, 12.9, -9.2, 7.6], [0.0, 2.1, -0.5, -1.7]),
    (60.0, 68.0, [0.0, 12.9, -9.6, 7.6], [0.0, 1.9, -1.5, -1.6]),
    (63.0, 70.5, [0.0, 12.7, -9.4, 7.4], [0.0, 1.6, -2.4, -1.1]),
    (67.0, 74.0, [0.0, 12.0, -7.4, 7.8], [0.0, 1.3, -3.2, -0.5]),
    (72.0, 78.2, [0.0, 10.7, -5.7, 8.0], [0.0, 1.1, -3.0, -0.3]),
    (77.0, 82.5, [0.0, 9.7, -4.4, 8.2], [0.0, 1.0, -2.4, -0.6]),
    (82.0, 86.6, [0.0, 8.8, -3.6, 8.7], [0.0, 1.0, -2.2, -0.8]),
    (88.0, 91.4, [0.0, 9.0, -4.6, 9.5], [0.0, 1.4, -2.3, -0.5]),
    (94.0, 96.2, [0.0, 9.5, -6.4, 9.8], [0.0, 1.8, -2.1, -0.2]),
    (100.0, 101.3, [0.0, 10.0, -8.0, 9.7], [0.0, 0.8, -1.8, -0.6]),
    (104.0, 104.8, [0.0, 6.1, -8.3, 7.9], [0.0, 0.0, -1.6, -1.4]),
    (110.0, 110.0, [0.0, 10.0, -9.0, 5.0], [0.0; 4]),
];

/// Moves a point of the fitted Starfield body to the same place on FO4's. Further out the surface's own offset holds.
fn onto_fo4_body(profile: &[ProfileRow], p: [f32; 3]) -> [f32; 3] {
    let Some(i) = profile.windows(2).position(|w| p[2] >= w[0].0 && p[2] < w[1].0) else { return p };
    let (lo, hi) = (&profile[i], &profile[i + 1]);
    let t = (p[2] - lo.0) / (hi.0 - lo.0);
    let mix = |a: f32, b: f32| a + (b - a) * t;
    let [inner, outer, back, front] = [0, 1, 2, 3].map(|k| (mix(lo.2[k], hi.2[k]), mix(lo.3[k], hi.3[k])));
    let offset = |v: f32, a: (f32, f32), b: (f32, f32)| {
        let t = if b.0 > a.0 { ((v - a.0) / (b.0 - a.0)).clamp(0.0, 1.0) } else { 1.0 };
        a.1 + (b.1 - a.1) * t
    };
    let x = p[0].abs();
    let dx = if x < inner.0 { offset(x, (0.0, 0.0), inner) } else { offset(x, inner, outer) };
    [p[0] + dx.copysign(p[0]), p[1] + offset(p[1], back, front), mix(lo.1, hi.1)]
}

type BuildDonor = ([f32; 3], Vec<(String, String, f32)>);

/// FO4 units off the body up to which apparel follows its build fully, and from which it no longer does.
const BUILD_NEAR: f32 = 3.0;
const BUILD_FAR: f32 = 8.0;

fn build_cell(position: [f32; 3]) -> [i32; 3] {
    position.map(|v| (v / BUILD_FAR).floor() as i32)
}

pub(crate) struct SkinContext {
    map: SkeletonMap,
    bones: HashMap<String, (String, usize, BindMatrix)>,
    cloth_bone_names: HashMap<String, String>,
    /// Unsimulated custom cloth bone (lowercase) -> its parent; it never moves off the parent.
    rigid_cloth: HashMap<String, String>,
    /// FO4 body under 3rd-person apparel: model-space vertices with their core bone weights (lowercase),
    /// which unsimulated cloth takes where the body is its nearest skinned surface.
    body_donors: Vec<([f32; 3], Vec<(String, f32)>)>,
    /// The same body for [`SkinContext::follow_build`], by [`build_cell`]: position, (bone, core bone, weight).
    body_build: HashMap<[i32; 3], Vec<BuildDonor>>,
    companion_binds: HashMap<String, Vec<BindMatrix>>,
    human_rigs: Vec<HumanRig>,
    sf_parent: HashMap<String, String>,
    /// Skin bone node -> body segment, so dismemberment hides the armour with the limb.
    body_segments: HashMap<usize, u32>,
    root: usize,
    pub cloth_blobs: u32,
    pub custom_cloth_bones: u32,
    pub unbound_cloth_bones: u32,
    pub cloth_dropped: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct SkinnedGeometry {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub influences: Vec<VertexInfluences>,
    pub instance: usize,
    pub reduced_vertices: u32,
    pub max_discarded_weight: f32,
    /// The Starfield human rig the shape was retargeted from, with its bind residual (metres).
    pub rig: Option<(String, f64)>,
    /// Dominant FO4 bone → (vertices, summed and maximum move from the Starfield pose, cm).
    pub fit: BTreeMap<String, (u32, f64, f64)>,
    /// Used source bones the human rig lacks: helpers (`L_Deltoid`) follow their FO4 segment, cloth stays rigid.
    pub rigless_bones: Vec<String>,
    /// Per vertex FO4 body segment (of its heaviest bone), FO4 human targets only.
    pub body_segments: Option<Vec<u32>>,
}

impl SkinContext {
    pub fn load(
        dest: &mut NifFile,
        skeleton: &Path,
        maps: &Path,
        source: &NifFile,
        companions: &[PathBuf],
        human_rig_dir: Option<&Path>,
        no_cloth_runtime: Option<&str>,
    ) -> Result<Self, String> {
        let map = SkeletonMap::load(maps, "starfield", "fo4").map_err(|e| e.to_string())?;
        let first_person = skeleton
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case("_1stperson"));
        // The FO4 bodies sit beside the 3rd-person skeleton (`skin_retarget_reference_paths`).
        let skeleton_dir = skeleton.parent().map(Path::to_path_buf);
        let skeleton = NifFile::load(skeleton.to_path_buf()).map_err(|e| e.to_string())?;
        let mut context = Self::install(dest, &skeleton, map)?;
        // Creature targets keep the Starfield names.
        if context.bones.contains_key("larm_upperarm") {
            let dir = human_rig_dir.ok_or("Starfield apparel on the FO4 human skeleton needs the Starfield human rigs")?;
            for relative in if first_person { FIRST_PERSON_RIGS } else { THIRD_PERSON_RIGS } {
                let path = dir.join(relative);
                let rig = havok_native::starfield_anim::rig::parse_rig(&path)
                    .map_err(|error| format!("Starfield human rig {}: {error}", path.display()))?;
                let rig = crate::sf_bone_map::SfHumanRig::from_parts(&rig, &skeleton)?;
                let bones = rig.sf_to_fo4()?;
                let face = face_bones(&path.with_file_name("skeleton_facebones.nif"))?;
                context.human_rigs.push(HumanRig { name: relative.to_string(), rig, bones, face });
            }
            // One actor per file: rigs rank by how well all its skins fit, so a shape on a single bone (a FaceGen
            // eye fits either rig) takes the file's rig, not the first (male) one.
            let rig_world = |rig: &HumanRig, name: &str| rig.bones.get(name).map(|(world, _)| *world);
            let mut totals = vec![0.0f64; context.human_rigs.len()];
            for shape in &source.blocks {
                let Some(instance) = reference(shape.get_field("Skin")).and_then(|id| source.get_block(id)) else { continue };
                let Some(NifValue::Array(binds)) =
                    reference(instance.get_field("Data")).and_then(|id| source.get_block(id)).and_then(|data| data.get_field("Bone List"))
                else {
                    continue;
                };
                let Ok(names) = source_bone_names(source, shape, instance, Some(&|name: &str| context.binds(name))) else { continue };
                for (total, rig) in totals.iter_mut().zip(&context.human_rigs) {
                    if let Ok(Some((residual, _))) = rig_fit(rig, shape, &names, binds, &vec![true; names.len()], &rig_world) {
                        *total += residual;
                    }
                }
            }
            let mut ranked: Vec<(f64, HumanRig)> = totals.into_iter().zip(std::mem::take(&mut context.human_rigs)).collect();
            ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
            context.human_rigs = ranked.into_iter().map(|(_, rig)| rig).collect();
            context.body_segments = body_segments(&skeleton, &context.bones);
            // The 3rd-person rig is the full hierarchy; the 1st-person rig has no leg twist bones.
            let full = dir.join(THIRD_PERSON_RIGS[0]);
            let rig = havok_native::starfield_anim::rig::parse_rig(&full)
                .map_err(|error| format!("Starfield human rig {}: {error}", full.display()))?;
            context.sf_parent = rig
                .parent_indices
                .iter()
                .enumerate()
                .filter_map(|(index, parent)| {
                    let parent = rig.bone_names.get(usize::try_from(*parent).ok()?)?;
                    Some((rig.bone_names[index].to_ascii_lowercase(), parent.clone()))
                })
                .collect();
        }
        context.install_cloth(dest, source, &skeleton, no_cloth_runtime, false)?;
        let needed = source_skin_binds(source, Some(&|name: &str| context.binds(name)))?
            .into_keys()
            .filter(|name| {
                context.map.lookup(name).is_none() && !context.cloth_bone_names.contains_key(name)
            })
            .collect::<HashSet<_>>();
        for path in companions {
            let companion = NifFile::load(path.clone())
                .map_err(|error| format!("cloth companion {}: {error}", path.display()))?;
            let owner_binds = source_skin_binds(&companion, Some(&|name: &str| context.binds(name)))?;
            let mut supplied = HashSet::new();
            for block in companion
                .blocks
                .iter()
                .filter(|block| block.type_name == "BSClothExtraData")
            {
                let blob = crate::cloth::byte_array_to_bytes(
                    block
                        .get_field("Binary Data")
                        .ok_or("cloth companion has no binary data")?,
                )
                .map_err(|error| error.to_string())?;
                let adapted = crate::sf_cloth::adapt_starfield_cloth(&blob, &skeleton, &context.map)
                    .and_then(|adapted| {
                        let validation = havok_native::api::cloth_validate(&adapted.blob)
                            .map_err(|error| error.to_string())?;
                        let validation: serde_json::Value =
                            serde_json::from_str(&validation).map_err(|error| error.to_string())?;
                        if validation["valid"] != true {
                            return Err(format!(
                                "cloth companion failed target validation: {validation}"
                            ));
                        }
                        Ok(adapted)
                    });
                // The owner NIF reports its own dropped simulation; a mesh riding its cloth still needs the cloth
                // bones, which then hang static.
                let (bones, simulated) = match adapted {
                    Ok(adapted) => (adapted.bones, true),
                    Err(reason) => (
                        crate::sf_cloth::starfield_cloth_bones(&blob, &skeleton, &context.map)
                            .map_err(|error| format!("cloth companion {reason}; cloth bones: {error}"))?,
                        false,
                    ),
                };
                let mut targets = HashSet::new();
                for binding in &bones {
                    let name = binding.source_name.to_ascii_lowercase();
                    if needed.contains(&name) {
                        let binds = owner_binds.get(&name).ok_or_else(|| {
                            format!(
                                "cloth companion has no skin bind for {}",
                                binding.source_name
                            )
                        })?;
                        context
                            .companion_binds
                            .entry(name.clone())
                            .or_default()
                            .extend(binds.iter().cloned());
                        supplied.insert(name);
                        targets.insert(binding.target_name.to_ascii_lowercase());
                    }
                }
                loop {
                    let parents: Vec<_> = bones
                        .iter()
                        .filter(|binding| {
                            targets.contains(&binding.target_name.to_ascii_lowercase())
                        })
                        .filter_map(|binding| {
                            binding
                                .custom
                                .as_ref()
                                .map(|custom| custom.parent.to_ascii_lowercase())
                        })
                        .collect();
                    let mut changed = false;
                    for parent in parents {
                        changed |= targets.insert(parent);
                    }
                    if !changed {
                        break;
                    }
                }
                context.install_cloth_bones(
                    dest,
                    bones
                        .into_iter()
                        .filter(|binding| {
                            targets.contains(&binding.target_name.to_ascii_lowercase())
                        })
                        .collect(),
                    simulated,
                )?;
            }
            if supplied.is_empty() {
                return Err(format!(
                    "cloth companion {} supplies no required skin bones",
                    path.display()
                ));
            }
        }
        // FaceGen heads keep their own donors: hair would otherwise follow the neck.
        let rig_sex = context.human_rigs.first().filter(|_| !first_person && no_cloth_runtime.is_none());
        if let Some((rig, dir)) = rig_sex.zip(skeleton_dir) {
            let body = dir.join(if rig.name.contains("female") { "femalebody.nif" } else { "malebody.nif" });
            if let Ok(body) = NifFile::load(body) {
                for (position, weights) in crate::skin_retarget::posed_body_weights(&body, &skeleton) {
                    let position = position.map(|v| v as f32);
                    if !context.rigid_cloth.is_empty() {
                        context.body_donors.push((position, weights.iter().map(|w| (w.core.clone(), w.weight as f32)).collect()));
                    }
                    let weights = weights.into_iter().map(|w| (w.bone, w.core, w.weight as f32)).collect();
                    context.body_build.entry(build_cell(position)).or_default().push((position, weights));
                }
            }
        }
        Ok(context)
    }

    /// Weapon skins (ammo belts) bind to the weapon's own preserved nodes, keyed by Starfield name.
    pub fn weapon(
        dest: &NifFile,
        source: &NifFile,
        scene_nodes: &HashMap<usize, usize>,
    ) -> Result<Self, String> {
        const IDENTITY: BindMatrix = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let root = dest.header.footer_roots.first().copied().unwrap_or(0) as usize;
        let (order, parents) = node_order_and_parents(dest);
        let mut worlds: HashMap<usize, BindMatrix> = HashMap::new();
        for id in order {
            let world = match parents.get(&id) {
                Some(parent) => mat4_mul(
                    worlds.get(parent).ok_or("weapon scene parent pose missing")?,
                    &scaled_local(&dest.blocks[id])?,
                ),
                // The skin root is the NIF root, so its own transform is not part of the bind.
                None => IDENTITY,
            };
            worlds.insert(id, world);
        }
        let mut bones = HashMap::new();
        for (source_id, dest_id) in scene_nodes {
            let (Some(NifValue::String(name)), Some(NifValue::String(dest_name))) = (
                source.blocks[*source_id].get_field("Name"),
                dest.blocks[*dest_id].get_field("Name"),
            ) else {
                continue;
            };
            let world = *worlds.get(dest_id).ok_or("weapon scene node has no pose")?;
            bones.insert(
                name.trim_end_matches('\0').to_ascii_lowercase(),
                (dest_name.clone(), *dest_id, world),
            );
        }
        Ok(Self {
            map: SkeletonMap::default(),
            bones,
            cloth_bone_names: HashMap::new(),
            rigid_cloth: HashMap::new(),
            body_donors: Vec::new(),
            body_build: HashMap::new(),
            companion_binds: HashMap::new(),
            human_rigs: Vec::new(),
            sf_parent: HashMap::new(),
            body_segments: HashMap::new(),
            root,
            cloth_blobs: 0,
            custom_cloth_bones: 0,
            unbound_cloth_bones: 0,
            cloth_dropped: Vec::new(),
        })
    }

    /// Cloth on a model skinned to its own nodes (props, furniture, weapons) simulates against them:
    /// FusionFramework hands the engine the model's own 3D as the cloth's skeleton root.
    pub fn install_own_cloth(&mut self, dest: &mut NifFile, source: &NifFile) -> Result<(), String> {
        let scene = dest.clone();
        self.install_cloth(dest, source, &scene, None, true)
    }

    /// A blob FO4 cannot simulate (unsupported Havok classes or contracts, or `no_cloth_runtime`) is
    /// dropped and counted; its mesh still converts, skinned statically.
    fn install_cloth(
        &mut self,
        dest: &mut NifFile,
        source: &NifFile,
        skeleton: &NifFile,
        no_cloth_runtime: Option<&str>,
        own_scene: bool,
    ) -> Result<(), String> {
        for block in &source.blocks {
            if block.type_name != "BSClothExtraData" {
                continue;
            }
            let data = block
                .get_field("Binary Data")
                .ok_or("Starfield cloth block has no binary data")?;
            let blob = crate::cloth::byte_array_to_bytes(data).map_err(|e| e.to_string())?;
            let adapted = match no_cloth_runtime {
                Some(reason) => Err(reason.to_string()),
                None if own_scene => crate::sf_cloth::adapt_own_scene_cloth(&blob, skeleton),
                None => crate::sf_cloth::adapt_starfield_cloth(&blob, skeleton, &self.map),
            }
            .and_then(|adapted| {
                let validation =
                    havok_native::api::cloth_validate(&adapted.blob).map_err(|e| e.to_string())?;
                let validation: serde_json::Value =
                    serde_json::from_str(&validation).map_err(|e| e.to_string())?;
                if validation["valid"] != true {
                    return Err(format!("Starfield cloth failed target validation: {validation}"));
                }
                Ok(adapted)
            });
            let adapted = match adapted {
                Ok(adapted) => adapted,
                Err(reason) => {
                    if !own_scene {
                        let bones = crate::sf_cloth::starfield_cloth_bones(&blob, skeleton, &self.map)
                            .map_err(|error| format!("{reason}; cloth bones: {error}"))?;
                        self.install_cloth_bones(dest, bones, false)?;
                    }
                    self.cloth_dropped.push(reason);
                    continue;
                }
            };
            self.install_cloth_bones(dest, adapted.bones, true)?;
            self.unbound_cloth_bones += adapted.unbound_unused.len() as u32;
            // No Name: BSExtraData serializes none (FO4 cloth NIFs carry no `CES` string).
            let id = dest.add_block("BSClothExtraData", None);
            dest.blocks[id].set_field(
                "Binary Data",
                crate::cloth::bytes_to_byte_array(&adapted.blob),
            );
            let root = &mut dest.blocks[self.root];
            let mut extras = match root.get_field("Extra Data List") {
                Some(NifValue::Array(values)) => values.clone(),
                _ => Vec::new(),
            };
            extras.push(NifValue::Ref(id as i32));
            root.set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
            root.set_field("Extra Data List", NifValue::Array(extras));
            self.cloth_blobs += 1;
        }
        Ok(())
    }

    fn install(dest: &mut NifFile, skeleton: &NifFile, map: SkeletonMap) -> Result<Self, String> {
        let (order, parents) = node_order_and_parents(skeleton);
        let mut copied = HashMap::new();
        let mut worlds = HashMap::new();
        let mut bones = HashMap::new();
        let root = dest.header.footer_roots.first().copied().unwrap_or(0) as usize;
        for source_id in order {
            let source = &skeleton.blocks[source_id];
            let parent_id = match parents.get(&source_id) {
                Some(parent) => *copied
                    .get(parent)
                    .ok_or("target skeleton has a parent cycle")?,
                None => root,
            };
            let local = scaled_local(source)?;
            let world = match parents.get(&source_id) {
                Some(parent) => mat4_mul(
                    worlds.get(parent).ok_or("missing target parent pose")?,
                    &local,
                ),
                None => local,
            };
            let mut fields = IndexMap::new();
            for key in ["Name", "Translation", "Rotation", "Scale"] {
                if let Some(value) = source.get_field(key) {
                    fields.insert(key.to_string(), value.clone());
                }
            }
            fields.insert("Flags".into(), NifValue::UInt(14));
            let dest_id = dest.add_block("NiNode", Some(fields));
            attach(dest, parent_id, dest_id);
            copied.insert(source_id, dest_id);
            worlds.insert(source_id, world);
            if let Some(NifValue::String(name)) = source.get_field("Name") {
                let name = name.trim_end_matches('\0').to_string();
                if bones
                    .insert(name.to_ascii_lowercase(), (name, dest_id, world))
                    .is_some()
                {
                    return Err("target skeleton contains duplicate bone names".into());
                }
            }
        }
        if bones.is_empty() {
            return Err("target skeleton has no named bones".into());
        }
        Ok(Self {
            map,
            bones,
            cloth_bone_names: HashMap::new(),
            rigid_cloth: HashMap::new(),
            body_donors: Vec::new(),
            body_build: HashMap::new(),
            companion_binds: HashMap::new(),
            human_rigs: Vec::new(),
            sf_parent: HashMap::new(),
            body_segments: HashMap::new(),
            root,
            cloth_blobs: 0,
            custom_cloth_bones: 0,
            unbound_cloth_bones: 0,
            cloth_dropped: Vec::new(),
        })
    }

    fn install_cloth_bones(
        &mut self,
        dest: &mut NifFile,
        bindings: Vec<crate::sf_cloth::ClothBoneBinding>,
        simulated: bool,
    ) -> Result<(), String> {
        for binding in bindings {
            let key = binding.target_name.to_ascii_lowercase();
            let skeleton_bone = binding.custom.is_none();
            if let Some((_, _, world)) = self.bones.get(&key) {
                if world
                    .iter()
                    .flatten()
                    .zip(binding.world.iter().flatten())
                    .any(|(a, b)| (a - b).abs() > 1e-3)
                {
                    return Err(format!(
                        "Starfield cloth has conflicting rest poses for {}",
                        binding.target_name
                    ));
                }
            } else if let Some(custom) = binding.custom {
                let (_, parent, parent_world) = self
                    .bones
                    .get(&custom.parent.to_ascii_lowercase())
                    .ok_or_else(|| {
                        format!(
                            "Starfield cloth custom bone {} has no parent {}",
                            binding.target_name, custom.parent
                        )
                    })?;
                let expected_world = mat4_mul(parent_world, &custom.local);
                if expected_world
                    .iter()
                    .flatten()
                    .zip(binding.world.iter().flatten())
                    .any(|(a, b)| (a - b).abs() > 1e-3)
                {
                    return Err(format!(
                        "Starfield cloth custom bone {} has an inconsistent rest pose",
                        binding.target_name
                    ));
                }
                let parent = *parent;
                let id = dest.add_block("NiNode", None);
                dest.blocks[id].set_field("Name", NifValue::String(binding.target_name.clone()));
                dest.blocks[id].set_field("Flags", NifValue::UInt(14));
                set_local(&mut dest.blocks[id], &custom.local);
                attach(dest, parent, id);
                if !simulated {
                    self.rigid_cloth.insert(key.clone(), custom.parent.to_ascii_lowercase());
                }
                self.bones
                    .insert(key, (binding.target_name.clone(), id, binding.world));
                self.custom_cloth_bones += 1;
            } else {
                return Err(format!(
                    "Starfield cloth target bone {} is missing",
                    binding.target_name
                ));
            }
            // A cloth skeleton is the whole rig. Its body bones that FO4 has, and its facial and eye bones, retarget
            // like a plain skin: treating them as cloth leaves FaceGen eyes off their sockets and buckles arms.
            if skeleton_bone || face_bone(&binding.source_name) {
                continue;
            }
            let source = binding.source_name.to_ascii_lowercase();
            if let Some(previous) = self
                .cloth_bone_names
                .insert(source, binding.target_name.clone())
            {
                if previous != binding.target_name {
                    return Err(format!(
                        "Starfield cloth has conflicting mappings for {}",
                        binding.source_name
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn convert(
        &self,
        source: &NifFile,
        shape: &NifBlock,
        mesh: &SfMeshData,
        dest: &mut NifFile,
    ) -> Result<SkinnedGeometry, String> {
        let weights = mesh
            .bone_influences
            .as_ref()
            .ok_or("skin has no mesh weights")?;
        if weights.len() != mesh.positions.len() {
            return Err("skin weight count does not match vertices".into());
        }
        let instance = source
            .get_block(
                reference(shape.get_field("Skin"))
                    .ok_or("weighted Starfield geometry has no skin instance")?,
            )
            .ok_or("missing Starfield skin instance")?;
        let data = source
            .get_block(
                reference(instance.get_field("Data")).ok_or("Starfield skin has no bone data")?,
            )
            .ok_or("missing Starfield bone data")?;
        let names = source_bone_names(source, shape, instance, Some(&|name: &str| self.binds(name)))?;
        let Some(NifValue::Array(binds)) = data.get_field("Bone List") else {
            return Err("Starfield skin has no inverse binds".into());
        };
        if names.len() != binds.len() || names.is_empty() {
            return Err("Starfield bone names and inverse binds disagree".into());
        }

        let mut target_refs = Vec::new();
        let mut target_binds = Vec::new();
        let mut target_indices = HashMap::new();
        let mut source_to_target = Vec::new();
        let mut repose = Vec::new();
        let mut source_pose = Vec::new();
        let mut rigless_bones = Vec::new();
        let mut used = vec![false; names.len()];
        for influence in weights {
            for &(index, weight) in &influence.slots {
                if !weight.is_finite() || weight < 0.0 {
                    return Err("invalid skin weight".into());
                }
                if weight > 0.0 {
                    *used
                        .get_mut(index)
                        .ok_or("mesh bone index exceeds skin palette")? = true;
                }
            }
        }
        let rig = self.choose_rig(shape, &names, binds, &used)?;
        for (source_index, (name, bind)) in names.iter().zip(binds).enumerate() {
            if !used[source_index] {
                source_to_target.push(None);
                repose.push(None);
                source_pose.push(None);
                continue;
            }
            if let Some(owner_binds) = self.companion_binds.get(&name.to_ascii_lowercase()) {
                if !owner_binds.contains(&source_bind_matrix(shape, bind)?) {
                    return Err(format!("cloth companion inverse bind disagrees for {name}"));
                }
            }
            let target_name = self
                .cloth_bone_names
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
                .or_else(|| self.map.lookup(name).filter(|target| self.bones.contains_key(&target.to_ascii_lowercase())))
                .or_else(|| self.bones.contains_key(&name.to_ascii_lowercase()).then_some(name.as_str()))
                // Meshes with their own rig copy name it `<bone>_Twin` (a security camera's `COM_Twin` for `COM`).
                .or_else(|| {
                    let base = name.strip_suffix("_Twin")?;
                    self.bones.contains_key(&base.to_ascii_lowercase()).then_some(base)
                })
                .or_else(|| self.mapped_rig_ancestor(name))
                // Starfield's facial rig and eye bones; FO4 heads carry neither.
                .or_else(|| {
                    face_bone(name)
                        .then(|| self.map.lookup("C_Head"))
                        .flatten()
                        .filter(|head| self.bones.contains_key(&head.to_ascii_lowercase()))
                })
                .or_else(|| self.map.lookup(name))
                .ok_or_else(|| format!("unmapped Starfield skin bone {name}"))?;
            let (_, _, target_world) = self
                .bones
                .get(&target_name.to_ascii_lowercase())
                .ok_or_else(|| {
                format!("target skeleton is missing {target_name} for {name}")
            })?;
            // Head parts need it: `BSFaceGenNiNode::FixSkinInstances` leaves a bone the actor skeleton lacks on
            // the file's detached node.
            let mut owner = target_name.to_ascii_lowercase();
            while let Some(parent) = self.rigid_cloth.get(&owner) {
                owner = parent.clone();
            }
            let (_, target_ref, owner_world) =
                self.bones.get(&owner).ok_or_else(|| format!("rigid cloth bone {target_name} has no parent {owner}"))?;
            let target_index = *target_indices.entry(*target_ref).or_insert_with(|| {
                let index = target_refs.len();
                target_refs.push(*target_ref);
                target_binds.push(mat4_affine_inverse(owner_world));
                index
            });
            if target_binds[target_index].is_none() || target_index > 255 {
                return Err("target skin has a singular bind or more than 256 bones".into());
            }
            source_to_target.push(Some(target_index));
            let raw_bind = source_bind_matrix(shape, bind)?;
            // Simulated cloth bones hang under FO4 parents with their Starfield local pose and stay rigid.
            // Unsimulated ones retarget with the skeleton bone they hang from.
            let lower = name.to_ascii_lowercase();
            let simulated = self.cloth_bone_names.contains_key(&lower) && !self.rigid_cloth.contains_key(&target_name.to_ascii_lowercase());
            let retarget = rig.filter(|_| !simulated).and_then(|(rig, _, shape_to_model)| {
                if let Some((sf_world, delta)) = rig.bones.get(&lower) {
                    return Some((mat4_mul(sf_world, &raw_bind), *delta));
                }
                // Helper bones the rig lacks, unsimulated cloth among them, take the shape's consensus pose and the
                // segment of the rig bone their FO4 target corresponds to. Facial and eye bones move with the head's
                // segment, even when a cloth skeleton gave them a node of their own.
                let segment = face_bone(name).then(|| self.map.lookup("C_Head")).flatten().unwrap_or(&owner);
                let (sf, _) = rig.rig.resolve(segment)?;
                Some((shape_to_model, rig.bones.get(&sf.to_ascii_lowercase())?.1))
            });
            if rig.is_some_and(|(rig, ..)| !rig.bones.contains_key(&lower)) {
                rigless_bones.push(name.clone());
            }
            if let Some((model, delta)) = retarget {
                // Starfield pose -> FO4 pose by the bone's segment delta: bone axis conventions differ
                // between the rigs (left limbs ~180 degrees, hands ~90), so a rigid per-bone move cannot.
                repose.push(Some(havok_scaled(&mat4_mul(&delta, &model))));
                source_pose.push(Some(havok_scaled(&model)));
            } else {
                // Starfield inverse binds consume raw shape-local metres. Geometry world
                // transforms are already in those binds and must not be baked a second time.
                repose.push(Some(mat4_mul(target_world, &havok_scaled(&raw_bind))));
                source_pose.push(None);
            }
        }

        let mut output = SkinnedGeometry {
            positions: Vec::with_capacity(weights.len()),
            normals: Vec::with_capacity(weights.len()),
            influences: Vec::with_capacity(weights.len()),
            instance: 0,
            reduced_vertices: 0,
            max_discarded_weight: 0.0,
            rig: rig.map(|(rig, residual, _)| (rig.name.clone(), residual)),
            fit: BTreeMap::new(),
            rigless_bones,
            body_segments: (!self.body_segments.is_empty()).then(Vec::new),
        };
        let mut posed = Vec::with_capacity(weights.len());
        for (vertex, influence) in weights.iter().enumerate() {
            let total: f32 = influence.slots.iter().map(|(_, w)| *w).sum();
            if !total.is_finite() || total <= 0.0 {
                return Err(format!(
                    "Starfield vertex {vertex} has no valid skin weights"
                ));
            }
            let mut position = [0.0; 3];
            let mut original = Some([0.0f32; 3]);
            let mut normal = [0.0; 3];
            for &(source_index, weight) in &influence.slots {
                if weight == 0.0 {
                    continue;
                }
                let transform = repose
                    .get(source_index)
                    .and_then(Option::as_ref)
                    .ok_or("mesh bone index exceeds skin palette")?;
                let weight = weight / total;
                let p = transform_point(transform, mesh.positions[vertex]);
                let n = transform_normal(
                    transform,
                    mesh.normals.get(vertex).copied().unwrap_or([0.0, 0.0, 1.0]),
                )
                .map_err(|error| {
                    format!(
                        "{error} at vertex {vertex}, source normal {:?}, bone {}",
                        mesh.normals.get(vertex),
                        names[source_index]
                    )
                })?;
                for axis in 0..3 {
                    position[axis] += p[axis] * weight;
                    normal[axis] += n[axis] * weight;
                }
                original = original.zip(source_pose[source_index].as_ref()).map(|(mut sum, pose)| {
                    let q = transform_point(pose, mesh.positions[vertex]);
                    (0..3).for_each(|axis| sum[axis] += q[axis] * weight);
                    sum
                });
            }
            posed.push((position, normal, original));
        }
        // Head parts and packs keep their shape: what mostly hangs on those bones. A jacket has a few points on the pack's, a
        // collar on the head's.
        let mostly_on = |test: &dyn Fn(&str) -> bool| {
            let on: Vec<bool> = names.iter().map(|name| test(name)).collect();
            let slots = || weights.iter().flat_map(|influence| influence.slots.iter());
            slots().filter(|(bone, _)| on[*bone]).map(|(_, weight)| *weight).sum::<f32>() * 2.0 > slots().map(|(_, weight)| *weight).sum::<f32>()
        };
        let pack = mostly_on(&|name| name.eq_ignore_ascii_case("C_BackPack"));
        let apparel = !pack && !mostly_on(&|name| face_bone(name) || name.eq_ignore_ascii_case("C_Head"));
        let profile = rig
            .filter(|(rig, ..)| !rig.name.starts_with("_1stperson"))
            .map(|(rig, ..)| if rig.name.contains("female") { FEMALE_PROFILE } else { MALE_PROFILE });
        // A pack goes along with the back it hangs on.
        if let Some(profile) = profile.filter(|_| pack) {
            const BACK: [f32; 3] = [0.0, -9.5, 98.0];
            let moved = onto_fo4_body(profile, BACK);
            posed.iter_mut().for_each(|(position, ..)| (0..3).for_each(|axis| position[axis] += moved[axis] - BACK[axis]));
        }
        if let Some(profile) = profile.filter(|_| apparel) {
            let arm: Vec<bool> = source_to_target
                .iter()
                .map(|target| target.is_some_and(|target| {
                    let bone = self.bone_name(target_refs[target]).to_ascii_lowercase();
                    bone.starts_with("larm_") || bone.starts_with("rarm_")
                }))
                .collect();
            for ((position, ..), influence) in posed.iter_mut().zip(weights) {
                let share = |only_arms: bool| influence.slots.iter().filter(|(bone, _)| !only_arms || arm[*bone]).map(|(_, weight)| *weight).sum::<f32>();
                let body = 1.0 - share(true) / share(false);
                let moved = onto_fo4_body(profile, *position);
                (0..3).for_each(|axis| position[axis] += (moved[axis] - position[axis]) * body);
            }
        }
        let positions: Vec<[f32; 3]> = posed.iter().map(|(position, ..)| *position).collect();
        let mut bound = self.bind_weights(&names, weights, &positions, &source_to_target, &mut target_refs, &mut target_binds, &mut target_indices)?;
        if apparel {
            self.follow_build(&positions, &mut bound, &mut target_refs, &mut target_binds, &mut target_indices)?;
        }
        for (vertex, ((position, normal, original), mut merged)) in posed.into_iter().zip(bound).enumerate() {
            merged.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let discarded: f32 = merged.iter().skip(4).map(|(_, weight)| *weight).sum();
            if discarded > 0.0 {
                output.reduced_vertices += 1;
            }
            output.max_discarded_weight = output.max_discarded_weight.max(discarded);
            merged.truncate(4);
            if let (Some(original), Some(&(bone, _))) = (original.filter(|_| rig.is_some()), merged.first()) {
                let moved = (0..3).map(|a| (position[a] - original[a]).powi(2)).sum::<f32>().sqrt() as f64
                    / HAVOK_SCALE
                    * 100.0;
                let entry = output.fit.entry(self.bone_name(target_refs[bone])).or_insert((0, 0.0, 0.0));
                entry.0 += 1;
                entry.1 += moved;
                entry.2 = entry.2.max(moved);
            }
            let retained: f32 = merged.iter().map(|(_, weight)| *weight).sum();
            for (_, weight) in &mut merged {
                *weight /= retained;
            }
            if let Some(segments) = &mut output.body_segments {
                let bone = target_refs[merged[0].0];
                segments.push(self.body_segments.get(&bone).copied().unwrap_or(TORSO_SEGMENT));
            }
            output.positions.push(position);
            output.normals.push(
                normalize(normal).map_err(|error| {
                    format!("{error} after blending vertex {vertex}: {normal:?}")
                })?,
            );
            output.influences.push(VertexInfluences { slots: merged });
        }

        let mut bone_list = Vec::new();
        for (index, bind) in target_binds.into_iter().enumerate() {
            let bind = bind.ok_or("singular target bind")?;
            let points = output
                .positions
                .iter()
                .zip(&output.influences)
                .filter(|(_, inf)| {
                    inf.slots
                        .iter()
                        .any(|(bone, weight)| *bone == index && *weight > 0.0)
                })
                .map(|(point, _)| transform_point(&bind, *point))
                .collect::<Vec<_>>();
            let mut center = [0.0; 3];
            if !points.is_empty() {
                for axis in 0..3 {
                    let lo = points.iter().map(|p| p[axis]).fold(f32::INFINITY, f32::min);
                    let hi = points
                        .iter()
                        .map(|p| p[axis])
                        .fold(f32::NEG_INFINITY, f32::max);
                    center[axis] = (lo + hi) * 0.5;
                }
            }
            let radius = points
                .iter()
                .map(|p| {
                    (0..3)
                        .map(|a| (p[a] - center[a]).powi(2))
                        .sum::<f32>()
                        .sqrt()
                })
                .fold(0.0, f32::max);
            let mut sphere = IndexMap::new();
            sphere.insert("Center".into(), NifValue::Vec3(center));
            sphere.insert("Radius".into(), NifValue::Float(radius as f64));
            let mut block = shape.clone();
            block.fields = IndexMap::new();
            set_local(&mut block, &bind);
            block.set_field("Scale", NifValue::Float(1.0));
            block.set_field("Bounding Sphere", NifValue::Struct(sphere));
            bone_list.push(NifValue::Struct(block.fields));
        }
        let mut data = IndexMap::new();
        data.insert("Num Bones".into(), NifValue::UInt(bone_list.len() as u64));
        data.insert("Bone List".into(), NifValue::Array(bone_list));
        let data = dest.add_block("BSSkin::BoneData", Some(data));
        let mut instance = IndexMap::new();
        instance.insert("Skeleton Root".into(), NifValue::Ref(self.root as i32));
        instance.insert("Data".into(), NifValue::Ref(data as i32));
        instance.insert("Num Bones".into(), NifValue::UInt(target_refs.len() as u64));
        instance.insert(
            "Bones".into(),
            NifValue::Array(
                target_refs
                    .into_iter()
                    .map(|id| NifValue::Ref(id as i32))
                    .collect(),
            ),
        );
        instance.insert("Num Scales".into(), NifValue::UInt(0));
        instance.insert("Scales".into(), NifValue::Array(Vec::new()));
        output.instance = dest.add_block("BSSkin::Instance", Some(instance));
        Ok(output)
    }
}

impl SkinContext {
    /// A twist bone its FO4 skeleton lacks (the 1st-person one has no `LLeg_Thigh_Low_skin`) rides its
    /// nearest mapped Starfield rig ancestor.
    fn mapped_rig_ancestor(&self, name: &str) -> Option<&str> {
        let mut bone = name.to_ascii_lowercase();
        loop {
            let parent = self.sf_parent.get(&bone)?;
            if let Some(target) = self.map.lookup(parent).filter(|t| self.bones.contains_key(&t.to_ascii_lowercase())) {
                return Some(target);
            }
            bone = parent.to_ascii_lowercase();
        }
    }

    /// The human rig under which every used bone's `rig world * inverse bind` agrees on one shape -> model
    /// transform.
    fn choose_rig(
        &self,
        shape: &NifBlock,
        names: &[String],
        binds: &[NifValue],
        used: &[bool],
    ) -> Result<Option<(&HumanRig, f64, BindMatrix)>, String> {
        // Ties (a shape on one bone fits every rig) keep the earlier rig: the file's own (see `load`).
        let pick = |world: &dyn Fn(&HumanRig, &str) -> Option<BindMatrix>| -> Result<Option<(&HumanRig, f64, BindMatrix)>, String> {
            let mut best: Option<(&HumanRig, f64, BindMatrix)> = None;
            for rig in &self.human_rigs {
                let Some((residual, mean)) = rig_fit(rig, shape, names, binds, used, world)? else { continue };
                if best.is_none_or(|(_, previous, _)| residual < previous) {
                    best = Some((rig, residual, mean));
                }
            }
            Ok(best)
        };
        let mut best = pick(&|rig, name| rig.bones.get(name).map(|(world, _)| *world))?;
        // FaceGen brows, lashes, eyes and teeth bind facial or eye bones alone, in head space: the face
        // skeleton places them.
        if best.is_none() {
            best = pick(&|rig, name| rig.face.get(name).copied())?;
        }
        // shortcut: a shape bound only to rig-less bones (backpacks on `C_BackPack`) takes the file's rig
        // (the male one when nothing else in the file tells) and its own transform as shape -> model; the
        // residual is unknown (infinite). Upgrade if a female-only piece binds to rig-less bones alone.
        if best.is_none() && used.iter().any(|used| *used) {
            if let Some(rig) = self.human_rigs.first() {
                let mut model = scaled_local(shape)?;
                // A few packs are saved without the origin their vertices are relative to and would lie at the feet.
                let pack = names.iter().zip(used).any(|(name, used)| *used && name.eq_ignore_ascii_case("C_BackPack"));
                if pack && model[..3].iter().all(|row| row[3] == 0.0) {
                    (0..3).for_each(|axis| model[axis][3] = SUIT_ORIGIN[axis]);
                }
                best = Some((rig, f64::INFINITY, model));
            }
        }
        Ok(best)
    }

    /// Each vertex's target bones and weights (summing to 1). Cloth FO4 does not simulate takes the `NEAREST`
    /// closest skinned surface: the shape's body vertices and, for 3rd-person apparel, `body_donors`.
    /// Head parts take no donors; with no surface the cloth keeps its chain root (`rigid_cloth`).
    #[allow(clippy::too_many_arguments)]
    fn bind_weights(
        &self,
        names: &[String],
        weights: &[VertexInfluences],
        positions: &[[f32; 3]],
        source_to_target: &[Option<usize>],
        target_refs: &mut Vec<usize>,
        target_binds: &mut Vec<Option<BindMatrix>>,
        target_indices: &mut HashMap<usize, usize>,
    ) -> Result<Vec<Vec<(usize, f32)>>, String> {
        const NEAREST: usize = 4;
        let rigid: Vec<bool> = names
            .iter()
            .map(|name| {
                self.cloth_bone_names
                    .get(&name.to_ascii_lowercase())
                    .is_some_and(|target| self.rigid_cloth.contains_key(&target.to_ascii_lowercase()))
            })
            .collect();
        let add = |merged: &mut Vec<(usize, f32)>, target: usize, weight: f32| match merged.iter_mut().find(|(bone, _)| *bone == target) {
            Some((_, value)) => *value += weight,
            None => merged.push((target, weight)),
        };
        // Per vertex: its non-cloth bones (weights over the whole total) and its cloth share.
        let mut own = Vec::with_capacity(weights.len());
        for influence in weights {
            let total: f32 = influence.slots.iter().map(|(_, weight)| *weight).sum();
            let (mut merged, mut share) = (Vec::new(), 0.0);
            for &(index, weight) in influence.slots.iter().filter(|(_, weight)| *weight != 0.0) {
                if rigid.get(index).copied().unwrap_or(false) {
                    share += weight / total;
                } else {
                    add(&mut merged, source_to_target[index].ok_or("missing used skin bone")?, weight / total);
                }
            }
            own.push((merged, share));
        }
        if own.iter().all(|(_, share)| *share == 0.0) {
            return Ok(own.into_iter().map(|(merged, _)| merged).collect());
        }
        let mut donors: Vec<([f32; 3], Vec<(usize, f32)>)> =
            own.iter().zip(positions).filter(|((_, share), _)| *share == 0.0).map(|((merged, _), p)| (*p, merged.clone())).collect();
        let head_part = weights
            .iter()
            .flat_map(|influence| &influence.slots)
            .any(|&(index, weight)| weight > 0.0 && (face_bone(&names[index]) || names[index].eq_ignore_ascii_case("C_Head")));
        if !head_part {
            for (position, bones) in &self.body_donors {
                let mut merged = Vec::new();
                for (bone, weight) in bones {
                    let Some((_, node, world)) = self.bones.get(bone) else { continue };
                    let target = *target_indices.entry(*node).or_insert_with(|| {
                        target_refs.push(*node);
                        target_binds.push(mat4_affine_inverse(world));
                        target_refs.len() - 1
                    });
                    add(&mut merged, target, *weight);
                }
                if !merged.is_empty() {
                    donors.push((*position, merged));
                }
            }
            if target_refs.len() > 256 {
                return Err("target skin has more than 256 bones".into());
            }
        }
        if donors.is_empty() {
            return weights
                .iter()
                .map(|influence| {
                    let total: f32 = influence.slots.iter().map(|(_, weight)| *weight).sum();
                    let mut merged = Vec::new();
                    for &(index, weight) in influence.slots.iter().filter(|(_, weight)| *weight != 0.0) {
                        add(&mut merged, source_to_target[index].ok_or("missing used skin bone")?, weight / total);
                    }
                    Ok(merged)
                })
                .collect();
        }
        let distance = |a: [f32; 3], b: [f32; 3]| (0..3).map(|axis| (a[axis] - b[axis]).powi(2)).sum::<f32>().sqrt();
        Ok(own
            .into_iter()
            .zip(positions)
            .map(|((mut merged, share), &position)| {
                if share == 0.0 {
                    return merged;
                }
                // shortcut: brute-force nearest (cloth x donor vertices, unsimulated-cloth shapes only); add a
                // grid if these shapes show up in regen timings.
                let mut nearest: Vec<(f32, usize)> = Vec::with_capacity(NEAREST + 1);
                for (index, (donor, _)) in donors.iter().enumerate() {
                    let d = distance(*donor, position);
                    if nearest.len() < NEAREST || d < nearest[NEAREST - 1].0 {
                        let at = nearest.partition_point(|(other, _)| *other <= d);
                        nearest.insert(at, (d, index));
                        nearest.truncate(NEAREST);
                    }
                }
                // Inverse distance, softened by a tenth of a unit so a coincident donor does not divide by zero.
                let closeness: Vec<f32> = nearest.iter().map(|(d, _)| 1.0 / (d + 0.1)).collect();
                let sum: f32 = closeness.iter().sum();
                for ((_, index), closeness) in nearest.iter().zip(&closeness) {
                    let donor = &donors[*index].1;
                    let donor_total: f32 = donor.iter().map(|(_, weight)| *weight).sum();
                    for &(target, weight) in donor {
                        add(&mut merged, target, share * closeness / sum * weight / donor_total);
                    }
                }
                merged
            })
            .collect())
    }

    /// FO4 widens a body by its `_skin` bones, about a fifth on an average build. Each core bone weight is shared out as
    /// the body right under the vertex shares that bone with its `_skin` helpers, so apparel widens with it.
    fn follow_build(
        &self,
        positions: &[[f32; 3]],
        bound: &mut [Vec<(usize, f32)>],
        target_refs: &mut Vec<usize>,
        target_binds: &mut Vec<Option<BindMatrix>>,
        target_indices: &mut HashMap<usize, usize>,
    ) -> Result<(), String> {
        const NEAREST: usize = 4;
        if self.body_build.is_empty() {
            return Ok(());
        }
        let core_names: HashMap<usize, &str> = self.bones.iter().map(|(name, (_, node, _))| (*node, name.as_str())).collect();
        for (position, weights) in positions.iter().zip(bound) {
            let cell = build_cell(*position);
            let mut nearest: Vec<(f32, &BuildDonor)> = (0..27)
                .filter_map(|n| self.body_build.get(&[cell[0] + n % 3 - 1, cell[1] + n / 3 % 3 - 1, cell[2] + n / 9 - 1]))
                .flatten()
                .map(|donor| ((0..3).map(|axis| (donor.0[axis] - position[axis]).powi(2)).sum::<f32>().sqrt(), donor))
                .filter(|(distance, _)| *distance < BUILD_FAR)
                .collect();
            nearest.sort_by(|a, b| a.0.total_cmp(&b.0));
            nearest.truncate(NEAREST);
            let Some(follows) = nearest.first().map(|(d, _)| ((BUILD_FAR - d) / (BUILD_FAR - BUILD_NEAR)).min(1.0)) else { continue };
            let mut shared: Vec<(usize, f32)> = Vec::new();
            for &(target, weight) in weights.iter() {
                let core = core_names.get(&target_refs[target]).copied().unwrap_or_default();
                let mut family: Vec<(&str, f32)> = Vec::new();
                for (distance, (_, bones)) in &nearest {
                    family.extend(bones.iter().filter(|(_, c, _)| c == core).map(|(bone, _, w)| (bone.as_str(), w / (distance + 0.1))));
                }
                let total: f32 = family.iter().map(|(_, w)| w).sum();
                let follows = if total > 0.0 { follows } else { 0.0 };
                let mut parts = vec![(target, weight * (1.0 - follows))];
                for (bone, share) in family.iter().filter(|_| follows > 0.0) {
                    let part = match self.bones.get(*bone) {
                        Some((_, node, world)) => *target_indices.entry(*node).or_insert_with(|| {
                            target_refs.push(*node);
                            target_binds.push(mat4_affine_inverse(world));
                            target_refs.len() - 1
                        }),
                        None => target,
                    };
                    parts.push((part, weight * follows * share / total));
                }
                for (part, weight) in parts.into_iter().filter(|(_, weight)| *weight > 0.0) {
                    match shared.iter_mut().find(|(bone, _)| *bone == part) {
                        Some((_, value)) => *value += weight,
                        None => shared.push((part, weight)),
                    }
                }
            }
            *weights = shared;
        }
        if target_refs.len() > 256 {
            return Err("target skin has more than 256 bones".into());
        }
        Ok(())
    }

    fn bone_name(&self, id: usize) -> String {
        self.bones
            .values()
            .find(|(_, bone, _)| *bone == id)
            .map(|(name, _, _)| name.clone())
            .unwrap_or_default()
    }

    fn binds(&self, name: &str) -> bool {
        self.bones.contains_key(&name.to_ascii_lowercase())
            || self.map.lookup(name).is_some_and(|target| self.bones.contains_key(&target.to_ascii_lowercase()))
    }
}

/// Installed bone node -> body segment: the first `BODY_SEGMENTS` part node on its skeleton chain.
fn body_segments(skeleton: &NifFile, bones: &HashMap<String, (String, usize, BindMatrix)>) -> HashMap<usize, u32> {
    let (_, parents) = node_order_and_parents(skeleton);
    let name_of = |id: usize| match skeleton.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => name.trim_end_matches('\0').to_ascii_lowercase(),
        _ => String::new(),
    };
    let mut segments = HashMap::new();
    for id in 0..skeleton.blocks.len() {
        let Some((_, dest_id, _)) = bones.get(&name_of(id)) else { continue };
        let mut node = Some(id);
        let segment = std::iter::from_fn(|| {
            let current = node?;
            node = parents.get(&current).copied();
            Some(name_of(current))
        })
        .find_map(|name| BODY_SEGMENTS.iter().find(|(part, _)| *part == name).map(|(_, segment)| *segment))
        .unwrap_or(TORSO_SEGMENT);
        segments.insert(*dest_id, segment);
    }
    segments
}

/// Metres -> FO4 units on the output side of an affine transform.
fn havok_scaled(matrix: &BindMatrix) -> BindMatrix {
    let mut out = *matrix;
    for row in &mut out[..3] {
        for value in row {
            *value *= HAVOK_SCALE;
        }
    }
    out
}

fn scaled_local(block: &NifBlock) -> Result<BindMatrix, String> {
    let mut local = local_of(block);
    let scale = match block.get_field("Scale") {
        Some(NifValue::Float(s)) => *s,
        Some(NifValue::UInt(s)) => *s as f64,
        Some(NifValue::Int(s)) => *s as f64,
        _ => 1.0,
    };
    for row in &mut local[..3] {
        for v in &mut row[..3] {
            *v *= scale;
        }
    }
    if !local.iter().flatten().all(|v| v.is_finite()) || mat4_affine_inverse(&local).is_none() {
        return Err("nonfinite or singular skin transform".into());
    }
    Ok(local)
}

/// Under `rig`'s `world` poses, the mean shape -> model of the used bones and how far they disagree
/// with it; `None` when the rig poses none of them.
fn rig_fit(
    rig: &HumanRig,
    shape: &NifBlock,
    names: &[String],
    binds: &[NifValue],
    used: &[bool],
    world: &dyn Fn(&HumanRig, &str) -> Option<BindMatrix>,
) -> Result<Option<(f64, BindMatrix)>, String> {
    let mut models = Vec::new();
    for ((name, bind), _) in names.iter().zip(binds).zip(used).filter(|(_, used)| **used) {
        if let Some(world) = world(rig, &name.to_ascii_lowercase()) {
            models.push(mat4_mul(&world, &source_bind_matrix(shape, bind)?));
        }
    }
    if models.is_empty() {
        return Ok(None);
    }
    let count = models.len() as f64;
    let mean: BindMatrix = std::array::from_fn(|r| std::array::from_fn(|c| models.iter().map(|m| m[r][c]).sum::<f64>() / count));
    let residual = models
        .iter()
        .map(|m| (0..3).flat_map(|r| (0..4).map(move |c| (m[r][c] - mean[r][c]).powi(2))).sum::<f64>().sqrt())
        .sum::<f64>()
        / count;
    Ok(Some((residual, mean)))
}

fn source_bind_matrix(shape: &NifBlock, bind: &NifValue) -> Result<BindMatrix, String> {
    let NifValue::Struct(fields) = bind else {
        return Err("invalid Starfield inverse bind".into());
    };
    let mut block = shape.clone();
    block.fields = fields.clone();
    scaled_local(&block)
}

fn source_skin_binds(
    source: &NifFile,
    binds: Option<&dyn Fn(&str) -> bool>,
) -> Result<HashMap<String, Vec<BindMatrix>>, String> {
    let mut result: HashMap<String, Vec<BindMatrix>> = HashMap::new();
    for shape in &source.blocks {
        let Some(instance) = reference(shape.get_field("Skin")).and_then(|id| source.get_block(id))
        else {
            continue;
        };
        let data = reference(instance.get_field("Data"))
            .and_then(|id| source.get_block(id))
            .ok_or("Starfield skin has no bone data")?;
        let names = source_bone_names(source, shape, instance, binds)?;
        let Some(NifValue::Array(binds)) = data.get_field("Bone List") else {
            return Err("Starfield skin has no inverse binds".into());
        };
        if names.len() != binds.len() {
            return Err("Starfield bone names and inverse binds disagree".into());
        }
        for (name, bind) in names.iter().zip(binds) {
            result
                .entry(name.to_ascii_lowercase())
                .or_default()
                .push(source_bind_matrix(shape, bind)?);
        }
    }
    Ok(result)
}

/// `binds` tells whether the target skeleton has a bone (by name or through the Starfield map).
pub(crate) fn source_bone_names(
    source: &NifFile,
    shape: &NifBlock,
    instance: &NifBlock,
    binds: Option<&dyn Fn(&str) -> bool>,
) -> Result<Vec<String>, String> {
    if let Some(names) = skin_attach_names(source, shape)? {
        // A part skinned in its own file names its vehicle's bone (`COM`) but moves with the bones its refs
        // name. A worn part names the wearer's bone (`C_BackPack`) and refs an in-file stand-in
        // (`C_BackPack_Twin`); bound to that, it draws at the actor's feet.
        if !names.iter().all(|name| named_in_file(source, name))
            && let Some(own) = in_file_bone_names(source, instance).filter(|own| own.len() == names.len())
            && !binds.is_some_and(|binds| names.iter().all(|name| binds(name)) && !own.iter().all(|name| binds(name)))
        {
            return Ok(own);
        }
        return Ok(names);
    }
    let Some(NifValue::Array(refs)) = instance.get_field("Bones") else {
        return Err("Starfield skin has no bone-name table".into());
    };
    refs.iter()
        .map(|value| {
            let block = reference(Some(value))
                .and_then(|id| source.get_block(id))
                .ok_or("Starfield skin has null bones and no SkinAttach")?;
            match block.get_field("Name") {
                Some(NifValue::String(name)) => Ok(name.trim_end_matches('\0').to_string()),
                _ => Err("Starfield skin bone has no name".into()),
            }
        })
        .collect()
}

/// The shape's SkinAttach table, when it names every bone; creature bodies carry a blank one.
fn skin_attach_names(source: &NifFile, shape: &NifBlock) -> Result<Option<Vec<String>>, String> {
    let Some(NifValue::Array(extras)) = shape.get_field("Extra Data List") else { return Ok(None) };
    for extra in extras {
        let Some(block) = reference(Some(extra)).and_then(|id| source.get_block(id)) else { continue };
        if block.type_name != "SkinAttach" {
            continue;
        }
        let Some(NifValue::Array(names)) = block.get_field("Bones") else {
            return Err("SkinAttach has no Bones table".into());
        };
        let names = names
            .iter()
            .map(|name| match name {
                NifValue::String(name) => Ok(name.trim_end_matches('\0').to_string()),
                _ => Err("SkinAttach has a nonstring bone name".to_string()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if names.iter().all(|name| !name.is_empty()) {
            return Ok(Some(names));
        }
    }
    Ok(None)
}

fn named_in_file(source: &NifFile, wanted: &str) -> bool {
    source.blocks.iter().any(|b| matches!(b.get_field("Name"), Some(NifValue::String(n)) if n.trim_end_matches('\0').eq_ignore_ascii_case(wanted)))
}

/// SkinAttach bones the shape's own file lacks: those of the skeleton it is worn on (or attached to).
pub(crate) fn borrowed_bone_names(source: &NifFile, shape: &NifBlock) -> Option<Vec<String>> {
    skin_attach_names(source, shape)
        .ok()
        .flatten()
        .filter(|names| !names.iter().all(|name| named_in_file(source, name)))
}

/// The skin instance's bone refs as names, when every ref is a named block of this file.
fn in_file_bone_names(source: &NifFile, instance: &NifBlock) -> Option<Vec<String>> {
    let Some(NifValue::Array(refs)) = instance.get_field("Bones") else { return None };
    refs.iter()
        .map(|value| match reference(Some(value)).and_then(|id| source.get_block(id))?.get_field("Name") {
            Some(NifValue::String(name)) if !name.trim_end_matches('\0').is_empty() => Some(name.trim_end_matches('\0').to_string()),
            _ => None,
        })
        .collect()
}

fn reference(value: Option<&NifValue>) -> Option<usize> {
    match value {
        Some(NifValue::Ref(id)) if *id >= 0 => Some(*id as usize),
        _ => None,
    }
}

fn attach(nif: &mut NifFile, parent: usize, child: usize) {
    let block = &mut nif.blocks[parent];
    let mut children = match block.get_field("Children") {
        Some(NifValue::Array(values)) => values.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(child as i32));
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children));
}

fn transform_point(matrix: &BindMatrix, point: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|r| {
        (matrix[r][3] + (0..3).map(|c| matrix[r][c] * point[c] as f64).sum::<f64>()) as f32
    })
}

fn transform_normal(matrix: &BindMatrix, normal: [f32; 3]) -> Result<[f32; 3], String> {
    let inverse = mat4_affine_inverse(matrix).ok_or("singular skin normal transform")?;
    normalize(std::array::from_fn(|r| {
        (0..3)
            .map(|c| inverse[c][r] * normal[c] as f64)
            .sum::<f64>() as f32
    }))
}

fn normalize(vector: [f32; 3]) -> Result<[f32; 3], String> {
    let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !length.is_finite() || length < 1e-12 {
        return Err("invalid skinned normal".into());
    }
    Ok(vector.map(|v| v / length))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(nif: &mut NifFile, name: &str, translation: [f32; 3]) -> usize {
        let id = nif.add_block("NiNode", None);
        nif.blocks[id].set_field("Name", NifValue::String(name.into()));
        nif.blocks[id].set_field("Translation", NifValue::Vec3(translation));
        id
    }

    fn extracted() -> PathBuf {
        PathBuf::from(std::env::var("B21_EXTRACTED").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted").into()))
    }

    /// FO4 Root > SPINE1 > SPINE2 (10 units up) and a Starfield rig whose C_Spine frame is turned
    /// 180 degrees about Z with C_Spine1 20 cm up.
    fn spine_scene() -> (NifFile, havok_native::starfield_anim::rig::RigData) {
        let mut skeleton = NifFile::new("fo4");
        let root = node(&mut skeleton, "Root", [0.0; 3]);
        let spine1 = node(&mut skeleton, "SPINE1", [0.0; 3]);
        let spine2 = node(&mut skeleton, "SPINE2", [0.0, 0.0, 10.0]);
        attach(&mut skeleton, root, spine1);
        attach(&mut skeleton, spine1, spine2);
        let pose = |translation: [f32; 3], rotation_xyzw: [f32; 4]| havok_native::starfield_anim::rig::RigTransform {
            translation,
            rotation_xyzw,
            scale: [1.0; 3],
        };
        let rig = havok_native::starfield_anim::rig::RigData {
            bone_names: vec!["C_Spine".into(), "C_Spine1".into()],
            parent_indices: vec![-1, 0],
            reference_pose: vec![pose([0.0; 3], [0.0, 0.0, 1.0, 0.0]), pose([0.0, 0.0, 0.2], [0.0, 0.0, 0.0, 1.0])],
            ..Default::default()
        };
        (skeleton, rig)
    }

    fn human_context() -> (NifFile, SkinContext) {
        let (skeleton, rig) = spine_scene();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("skeleton_starfield_to_fo4.yaml"), "bones:\n  C_Spine: SPINE1\n  C_Spine1: SPINE2\n").unwrap();
        let map = SkeletonMap::load(dir.path(), "starfield", "fo4").unwrap();
        let mut dest = NifFile::new("fo4");
        let mut context = SkinContext::install(&mut dest, &skeleton, map).unwrap();
        let human = crate::sf_bone_map::SfHumanRig::from_parts(&rig, &skeleton).unwrap();
        let bones = human.sf_to_fo4().unwrap();
        context.human_rigs.push(HumanRig { name: "test".into(), rig: human, bones, face: HashMap::new() });
        (dest, context)
    }

    #[test]
    fn a_pack_saved_without_its_origin_still_sits_on_the_back() {
        let (_, context) = human_context();
        let bind = NifValue::Struct(NifBlock::new(0, "NiNode").fields);
        let height = |z: f64| {
            let mut shape = NifBlock::new(0, "BSGeometry");
            let mut local = local_of(&shape);
            local[2][3] = z;
            set_local(&mut shape, &local);
            context.choose_rig(&shape, &["C_BackPack".into()], std::slice::from_ref(&bind), &[true]).unwrap().unwrap().2[2][3]
        };
        assert_eq!((height(0.0), height(1.5)), (SUIT_ORIGIN[2], 1.5));
    }

    #[test]
    fn human_apparel_follows_the_segment_not_the_bone_frame() {
        let (mut dest, context) = human_context();

        let mut source = NifFile::new("starfield");
        let shape = source.add_block("BSGeometry", None);
        let mut names = IndexMap::new();
        names.insert("Bones".into(), NifValue::Array(vec![NifValue::String("C_Spine".into())]));
        let names = source.add_block("SkinAttach", Some(names));
        source.blocks[shape].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(names as i32)]));
        let mut bind = NifBlock::new(0, "NiNode");
        let mut flip = local_of(&bind);
        flip[0][0] = -1.0;
        flip[1][1] = -1.0;
        set_local(&mut bind, &flip);
        let mut data = IndexMap::new();
        data.insert("Bone List".into(), NifValue::Array(vec![NifValue::Struct(bind.fields)]));
        let data = source.add_block("BSSkin::BoneData", Some(data));
        let mut instance = IndexMap::new();
        instance.insert("Data".into(), NifValue::Ref(data as i32));
        instance.insert("Bones".into(), NifValue::Array(vec![NifValue::Ref(-1)]));
        let instance = source.add_block("BSSkin::Instance", Some(instance));
        source.blocks[shape].set_field("Skin", NifValue::Ref(instance as i32));
        let mesh = SfMeshData {
            positions: vec![[0.05, 0.0, 0.1]],
            normals: vec![[1.0, 0.0, 0.0]],
            uvs: vec![[0.0, 0.0]],
            uv2: None,
            triangles: Vec::new(),
            vertex_colors: None,
            bone_influences: Some(vec![VertexInfluences { slots: vec![(0, 1.0)] }]),
        };
        let skin = context.convert(&source, &source.blocks[shape], &mesh, &mut dest).unwrap();
        // Halfway up the 20 cm Starfield segment lands halfway up the 10 unit FO4 one; x keeps its side.
        let [x, y, z] = skin.positions[0];
        assert!((x - 0.05 * HAVOK_SCALE as f32).abs() < 1e-3 && y.abs() < 1e-3 && (z - 5.0).abs() < 1e-3, "{:?}", skin.positions[0]);
        assert!((skin.normals[0][0] - 1.0).abs() < 1e-4);
        assert_eq!(skin.rig.as_ref().map(|(name, _)| name.as_str()), Some("test"));
        assert_eq!(skin.body_segments, None);
        assert_eq!(skin.fit["SPINE1"].0, 1);
    }

    #[test]
    fn skin_bones_take_the_body_segment_of_their_limb() {
        let mut skeleton = NifFile::new("fo4");
        let mut add = |name: &str, parent: Option<usize>| {
            let id = node(&mut skeleton, name, [0.0; 3]);
            if let Some(parent) = parent {
                attach(&mut skeleton, parent, id);
            }
            id
        };
        let root = add("Root", None);
        let chest = add("Chest", Some(root));
        let neck = add("Neck", Some(chest));
        add("HEAD", Some(neck));
        let collar = add("RArm_Collarbone", Some(chest));
        let upper = add("RArm_UpperArm", Some(collar));
        add("RArm_Hand", Some(upper));
        let thigh = add("LLeg_Thigh", Some(root));
        add("LLeg_Foot", Some(thigh));
        let mut dest = NifFile::new("fo4");
        let context = SkinContext::install(&mut dest, &skeleton, SkeletonMap::default()).unwrap();
        let segments = body_segments(&skeleton, &context.bones);
        let of = |name: &str| segments[&context.bones[name].1];
        assert_eq!(
            ["head", "rarm_collarbone", "rarm_hand", "lleg_foot", "chest"].map(of),
            [1, TORSO_SEGMENT, 2, 6, TORSO_SEGMENT]
        );
    }

    #[test]
    fn weapon_skin_binds_to_preserved_nodes_by_source_name_relative_to_root() {
        let mut source = NifFile::new("starfield");
        let source_root = node(&mut source, "WEAPON", [0.0; 3]);
        let source_belt = node(&mut source, "MiscA07", [0.0; 3]);
        let mut dest = NifFile::new("fo4");
        let root = node(&mut dest, "WEAPON", [5.0, 0.0, 0.0]);
        let parent = node(&mut dest, "Belt", [0.0, 1.0, 0.0]);
        let belt = node(&mut dest, "WeaponExtra1", [0.0, 0.0, 2.0]);
        attach(&mut dest, root, parent);
        attach(&mut dest, parent, belt);
        let scene = HashMap::from([(source_root, root), (source_belt, belt)]);
        let context = SkinContext::weapon(&dest, &source, &scene).unwrap();
        let (name, id, world) = &context.bones["misca07"];
        assert_eq!((name.as_str(), *id), ("WeaponExtra1", belt));
        assert_eq!([world[0][3], world[1][3], world[2][3]], [0.0, 1.0, 2.0]);
    }

    fn fixture() -> (NifFile, usize, SfMeshData, NifFile, SkinContext) {
        let mut source = NifFile::new("starfield");
        let shape = source.add_block("BSGeometry", None);
        source.blocks[shape].set_field("Translation", NifValue::Vec3([0.0, 0.0, 9.0]));
        let mut names = IndexMap::new();
        names.insert(
            "Bones".into(),
            NifValue::Array(
                (0..6)
                    .map(|i| NifValue::String(format!("Source{i}")))
                    .collect(),
            ),
        );
        let names = source.add_block("SkinAttach", Some(names));
        source.blocks[shape].set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(names as i32)]),
        );
        let mut bind = IndexMap::new();
        bind.insert("Translation".into(), NifValue::Vec3([0.0, 0.0, 2.0]));
        let mut data = IndexMap::new();
        data.insert(
            "Bone List".into(),
            NifValue::Array(vec![NifValue::Struct(bind); 6]),
        );
        let data = source.add_block("BSSkin::BoneData", Some(data));
        let mut instance = IndexMap::new();
        instance.insert("Data".into(), NifValue::Ref(data as i32));
        instance.insert("Bones".into(), NifValue::Array(vec![NifValue::Ref(-1); 6]));
        let instance = source.add_block("BSSkin::Instance", Some(instance));
        source.blocks[shape].set_field("Skin", NifValue::Ref(instance as i32));
        let mesh = SfMeshData {
            positions: vec![[0.0, 0.0, 1.0]],
            normals: vec![[0.0, 0.0, 1.0]],
            uvs: vec![[0.0, 0.0]],
            uv2: None,
            triangles: Vec::new(),
            vertex_colors: None,
            bone_influences: Some(vec![VertexInfluences {
                slots: vec![(0, 0.2), (1, 0.2), (2, 0.2), (3, 0.2), (4, 0.1), (5, 0.1)],
            }]),
        };
        let mut skeleton = NifFile::new("fo4");
        for i in 0..5 {
            let bone = node(&mut skeleton, &format!("Target{i}"), [0.0, 0.0, 10.0]);
            attach(&mut skeleton, 0, bone);
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("skeleton_starfield_to_fo4.yaml"),
            "bones:\n  Source0: Target0\n  Source1: Target0\n  Source2: Target1\n  Source3: Target2\n  Source4: Target3\n  Source5: Target4\n").unwrap();
        let map = SkeletonMap::load(dir.path(), "starfield", "fo4").unwrap();
        let mut dest = NifFile::new("fo4");
        let context = SkinContext::install(&mut dest, &skeleton, map).unwrap();
        (source, shape, mesh, dest, context)
    }

    fn attached_part(attach: &str, own: &str) -> (NifFile, usize, usize) {
        let mut nif = NifFile::new("starfield");
        let own = node(&mut nif, own, [0.0; 3]);
        let shape = nif.add_block("BSGeometry", None);
        let mut table = IndexMap::new();
        table.insert("Bones".into(), NifValue::Array(vec![NifValue::String(attach.into())]));
        let table = nif.add_block("SkinAttach", Some(table));
        nif.blocks[shape].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(table as i32)]));
        let mut instance = IndexMap::new();
        instance.insert("Bones".into(), NifValue::Array(vec![NifValue::Ref(own as i32)]));
        let instance = nif.add_block("BSSkin::Instance", Some(instance));
        (nif, shape, instance)
    }

    #[test]
    fn worn_stand_ins_yield_to_the_wearer_bone_the_target_has() {
        let target = |name: &str| ["c_backpack", "com", "c_spine"].contains(&name.to_ascii_lowercase().as_str());
        let names = |attach: &str, own: &str, binds: Option<&dyn Fn(&str) -> bool>| {
            let (nif, shape, instance) = attached_part(attach, own);
            source_bone_names(&nif, &nif.blocks[shape], &nif.blocks[instance], binds).unwrap()
        };
        assert_eq!(names("C_BackPack", "C_BackPack_Twin", Some(&target)), ["C_BackPack"]);
        assert_eq!(names("C_BackPack", "C_BackPack_Twin", None), ["C_BackPack_Twin"], "no target: own nodes");
        assert_eq!(names("COM", "C_Spine", Some(&target)), ["C_Spine"]);
        assert_eq!(names("C_Link02", "C_Sword", Some(&target)), ["C_Sword"], "a wearer bone the target lacks");

        let (nif, shape, _) = attached_part("C_BackPack", "C_BackPack_Twin");
        assert_eq!(borrowed_bone_names(&nif, &nif.blocks[shape]), Some(vec!["C_BackPack".to_string()]));
        let (nif, shape, _) = attached_part("C_Spine", "C_Spine");
        assert_eq!(borrowed_bone_names(&nif, &nif.blocks[shape]), None, "bones of its own file");
    }

    #[test]
    fn null_bone_refs_use_skinattach_and_raw_local_bind_once() {
        let (source, shape, mesh, mut dest, context) = fixture();
        let result = context
            .convert(&source, &source.blocks[shape], &mesh, &mut dest)
            .unwrap();
        assert!((result.positions[0][2] - (10.0 + 3.0 * HAVOK_SCALE as f32)).abs() < 0.0001);
        assert_eq!(result.normals[0], [0.0, 0.0, 1.0]);
        assert_eq!(result.influences[0].slots.len(), 4);
        assert!((result.influences[0].slots[0].1 - 0.4 / 0.9).abs() < 1e-6);
        assert_eq!(result.reduced_vertices, 1);
        assert!((result.max_discarded_weight - 0.1).abs() < 1e-6);
        assert!(
            (result.influences[0]
                .slots
                .iter()
                .map(|(_, w)| w)
                .sum::<f32>()
                - 1.0)
                .abs()
                < 1e-6
        );
        let instance = &dest.blocks[result.instance];
        let data = reference(instance.get_field("Data")).unwrap();
        let NifValue::Array(binds) = dest.blocks[data].get_field("Bone List").unwrap() else {
            panic!()
        };
        for bind in binds {
            let NifValue::Struct(fields) = bind else {
                panic!()
            };
            let mut block = source.blocks[shape].clone();
            block.fields = fields.clone();
            let p = transform_point(&scaled_local(&block).unwrap(), [0.0, 0.0, 10.0]);
            assert_eq!(p, [0.0; 3]);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skin.nif");
        dest.save(Some(path.clone())).unwrap();
        let reloaded = NifFile::load(path).unwrap();
        assert_eq!(reloaded.find_blocks("BSSkin::Instance").len(), 1);
        assert_eq!(reloaded.find_blocks("BSSkin::BoneData").len(), 1);
    }

    #[test]
    fn invalid_palette_and_missing_names_fail_instead_of_emitting_rigid_geometry() {
        let (mut source, shape, mut mesh, mut dest, context) = fixture();
        mesh.bone_influences.as_mut().unwrap()[0].slots = vec![(6, 1.0)];
        assert!(
            context
                .convert(&source, &source.blocks[shape], &mesh, &mut dest)
                .unwrap_err()
                .contains("exceeds skin palette")
        );
        mesh.bone_influences.as_mut().unwrap()[0].slots = vec![(0, 1.0)];
        source.blocks[shape].set_field("Extra Data List", NifValue::Array(Vec::new()));
        assert!(
            context
                .convert(&source, &source.blocks[shape], &mesh, &mut dest)
                .unwrap_err()
                .contains("null bones")
        );
    }

    #[test]
    fn unused_palette_entries_need_no_target_bone() {
        let (mut source, shape, mut mesh, mut dest, context) = fixture();
        let names_id = reference(
            match source.blocks[shape].get_field("Extra Data List").unwrap() {
                NifValue::Array(extras) => extras.first(),
                _ => panic!(),
            },
        )
        .unwrap();
        let NifValue::Array(names) = source.blocks[names_id].get_field_mut("Bones").unwrap() else {
            panic!()
        };
        names[5] = NifValue::String("UnusedWithoutTarget".into());
        mesh.bone_influences.as_mut().unwrap()[0].slots = vec![(0, 1.0), (5, 0.0)];
        let output = context
            .convert(&source, &source.blocks[shape], &mesh, &mut dest)
            .unwrap();
        assert_eq!(output.influences[0].slots, vec![(0, 1.0)]);
        mesh.bone_influences.as_mut().unwrap()[0].slots = vec![(5, 1.0)];
        assert!(
            context
                .convert(&source, &source.blocks[shape], &mesh, &mut dest)
                .unwrap_err()
                .contains("unmapped Starfield skin bone")
        );
    }

    #[test]
    fn authored_cloth_bone_is_installed_and_used_by_the_skin() {
        for simulated in [true, false] {
            let (mut source, shape, mut mesh, mut dest, mut context) = fixture();
            let names_id = reference(
                match source.blocks[shape].get_field("Extra Data List").unwrap() {
                    NifValue::Array(extras) => extras.first(),
                    _ => panic!(),
                },
            )
            .unwrap();
            let NifValue::Array(names) = source.blocks[names_id].get_field_mut("Bones").unwrap() else {
                panic!()
            };
            names[5] = NifValue::String("AuthoredClothBone".into());
            mesh.bone_influences.as_mut().unwrap()[0].slots = vec![(5, 1.0)];
            assert!(
                context
                    .convert(&source, &source.blocks[shape], &mesh, &mut dest)
                    .unwrap_err()
                    .contains("unmapped Starfield skin bone")
            );
            let mut local = local_of(&NifBlock::new(0, "NiNode"));
            local[2][3] = 1.0;
            let world = mat4_mul(&context.bones["target0"].2, &local);
            context
                .install_cloth_bones(
                    &mut dest,
                    vec![crate::sf_cloth::ClothBoneBinding {
                        source_name: "AuthoredClothBone".into(),
                        target_name: "AuthoredClothBone".into(),
                        world,
                        custom: Some(crate::sf_cloth::ClothBoneNode {
                            parent: "Target0".into(),
                            local,
                        }),
                    }],
                    simulated,
                )
                .unwrap();
            assert_eq!(context.custom_cloth_bones, 1);
            let skin = context
                .convert(&source, &source.blocks[shape], &mesh, &mut dest)
                .unwrap();
            let (name, id, _) = &context.bones["authoredclothbone"];
            assert_eq!(name, "AuthoredClothBone");
            assert_eq!(local_of(&dest.blocks[*id])[2][3], 1.0);
            let (_, bound, bound_world) = if simulated { &context.bones["authoredclothbone"] } else { &context.bones["target0"] };
            assert_eq!(
                dest.blocks[skin.instance].get_field("Bones"),
                Some(&NifValue::Array(vec![NifValue::Ref(*bound as i32)])),
                "simulated {simulated}"
            );
            let data = reference(dest.blocks[skin.instance].get_field("Data")).unwrap();
            let Some(NifValue::Array(list)) = dest.blocks[data].get_field("Bone List") else { panic!() };
            let NifValue::Struct(fields) = &list[0] else { panic!() };
            let mut bind = NifBlock::new(0, "NiNode");
            bind.fields = fields.clone();
            let rest = mat4_mul(bound_world, &local_of(&bind));
            for (row, values) in rest.iter().enumerate() {
                for (column, value) in values.iter().enumerate() {
                    assert!((value - if row == column { 1.0 } else { 0.0 }).abs() < 1e-4, "simulated {simulated}: rest {rest:?}");
                }
            }
            assert!((skin.positions[0][2] - (11.0 + 3.0 * HAVOK_SCALE as f32)).abs() < 0.0001);
        }
    }

    #[test]
    fn cloth_binding_cannot_replace_an_existing_bone_rest_pose() {
        let (_, _, _, mut dest, mut context) = fixture();
        let mut world = context.bones["target0"].2;
        world[0][3] += 1.0;
        let error = context
            .install_cloth_bones(
                &mut dest,
                vec![crate::sf_cloth::ClothBoneBinding {
                    source_name: "Source0".into(),
                    target_name: "Target0".into(),
                    world,
                    custom: None,
                }],
                true,
            )
            .unwrap_err();
        assert!(error.contains("conflicting rest poses"));
        assert_eq!(context.custom_cloth_bones, 0);
    }

    /// Every piece binds the `_skin` helpers that widen the FO4 body, legs and jacket alike.
    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_uniform_follows_the_body_build() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let family = extracted().join("starfield/meshes/clothes/outfit_employee_uniform_formal_01");
        let dir = tempfile::tempdir().unwrap();
        let options = crate::sf_convert::SfConvertOptions {
            geometries_root: extracted().join("starfield/geometries"),
            material_path_rewriter: None,
            target_skeleton: Some(extracted().join("fo4/meshes/actors/character/characterassets/skeleton.nif")),
            translation_maps_dir: Some(repo.join("crates/conversion/src/embedded/translation_maps")),
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        for piece in ["lowerbody", "upperbody", "sleeves"] {
            let output = dir.path().join(format!("{piece}.nif"));
            let source = family.join(format!("outfit_employee_uniform_formal_{piece}_01_f.nif"));
            crate::sf_convert::convert_starfield_nif(&source, &output, &options).unwrap();
            let converted = NifFile::load(output).unwrap();
            let mut names = Vec::new();
            for instance in converted.find_blocks("BSSkin::Instance") {
                let Some(NifValue::Array(bones)) = converted.blocks[instance].get_field("Bones") else { panic!() };
                for bone in bones {
                    let NifValue::Ref(id) = bone else { panic!() };
                    let Some(NifValue::String(name)) = converted.blocks[*id as usize].get_field("Name") else { panic!() };
                    names.push(name.clone());
                }
            }
            let expected: &[&str] = match piece {
                "lowerbody" => &["LLeg_Thigh_skin", "RLeg_Calf_skin"],
                "upperbody" => &["Belly_skin", "Chest_skin"],
                _ => &["LArm_UpperTwist1_skin"],
            };
            for bone in expected {
                assert!(names.iter().any(|name| name == bone), "{piece} does not bind {bone}: {names:?}");
            }
        }
    }

    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_city_cape_cloth_simulates() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = extracted().join("starfield/meshes/clothes/outfit_city/outfit_city_f.nif");
        let dir = tempfile::tempdir().unwrap();
        let options = crate::sf_convert::SfConvertOptions {
            geometries_root: extracted().join("starfield/geometries"),
            material_path_rewriter: None,
            target_skeleton: Some(extracted().join("fo4/meshes/actors/character/characterassets/skeleton.nif")),
            translation_maps_dir: Some(repo.join("crates/conversion/src/embedded/translation_maps")),
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let output = dir.path().join("cape.nif");
        let report = crate::sf_convert::convert_starfield_nif(&source, &output, &options).unwrap();
        assert_eq!((report.cloth_blobs, report.cloth_dropped.len()), (1, 0), "{:?}", report.cloth_dropped);
        let converted = NifFile::load(output).unwrap();
        let [cloth] = converted.find_blocks("BSClothExtraData")[..] else { panic!("one cloth blob") };
        let blob = crate::cloth::byte_array_to_bytes(converted.blocks[cloth].get_field("Binary Data").unwrap()).unwrap();
        let validation: serde_json::Value =
            serde_json::from_str(&havok_native::api::cloth_validate(&blob).unwrap()).unwrap();
        assert_eq!(validation["valid"], true, "{validation}");
        let [shape] = converted.find_blocks("BSSubIndexTriShape")[..] else { panic!("one jacket shape") };
        let Some(NifValue::Ref(skin)) = converted.blocks[shape].get_field("Skin") else { panic!() };
        let Some(NifValue::Array(bones)) = converted.blocks[*skin as usize].get_field("Bones") else { panic!() };
        let cloth_bones = bones
            .iter()
            .filter(|bone| {
                let NifValue::Ref(id) = bone else { panic!() };
                matches!(converted.blocks[*id as usize].get_field("Name"), Some(NifValue::String(name)) if name.starts_with("Cloth_"))
            })
            .count();
        assert!(cloth_bones >= 30, "the jacket binds {cloth_bones} simulated cloth bones");
    }

    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_doctor_coat_cloth_fo4_cannot_run_retargets_with_the_body() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = extracted().join("starfield/meshes/clothes/outfit_medical_doctor_01/outfit_medical_doctor_upperbody_01_m.nif");
        let skeleton_path = extracted().join("fo4/meshes/actors/character/characterassets/skeleton.nif");
        let dir = tempfile::tempdir().unwrap();
        let options = crate::sf_convert::SfConvertOptions {
            geometries_root: extracted().join("starfield/geometries"),
            material_path_rewriter: None,
            target_skeleton: Some(skeleton_path.clone()),
            translation_maps_dir: Some(repo.join("crates/conversion/src/embedded/translation_maps")),
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let output = dir.path().join("coat.nif");
        let report = crate::sf_convert::convert_starfield_nif(&source, &output, &options).unwrap();
        assert_eq!(report.cloth_blobs, 0, "FO4 cannot run the coat's tapered-capsule cloth: {:?}", report.cloth_dropped);
        assert!(report.skin_fit.contains_key("Chest") && report.skin_fit.contains_key("LArm_UpperArm"), "{:?}", report.skin_fit.keys());
        let src = NifFile::load(source).unwrap();
        let geometry = src.blocks.iter().find(|b| b.type_name == "BSGeometry").unwrap();
        let instance = src.get_block(reference(geometry.get_field("Skin")).unwrap()).unwrap();
        let names = source_bone_names(&src, geometry, instance, None).unwrap();
        let mesh = crate::sf_mesh::read_sf_mesh(&crate::sf_mesh::resolve_geometry_path(
            &extracted().join("starfield/geometries"),
            &crate::sf_convert::external_mesh_path(geometry).unwrap(),
        ))
        .unwrap();
        let cloth: Vec<f32> = mesh
            .bone_influences
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| {
                let total: f32 = v.slots.iter().map(|(_, w)| w).sum();
                v.slots.iter().filter(|(i, _)| names[*i].starts_with("Cloth")).map(|(_, w)| w).sum::<f32>() / total
            })
            .collect();
        let converted = NifFile::load(output).unwrap();
        let [shape] = converted.find_blocks("BSSubIndexTriShape")[..] else { panic!() };
        let Some(NifValue::Array(vertices)) = converted.blocks[shape].get_field("Vertex Data") else { panic!() };
        let positions: Vec<[f32; 3]> = vertices
            .iter()
            .map(|v| {
                let NifValue::Struct(f) = v else { panic!() };
                match f.get("Vertex") {
                    Some(NifValue::Vec3(p)) => *p,
                    Some(NifValue::Struct(p)) => ["x", "y", "z"].map(|k| match p.get(k) {
                        Some(NifValue::Float(x)) => *x as f32,
                        _ => 0.0,
                    }),
                    other => panic!("{other:?}"),
                }
            })
            .collect();
        let skeleton = NifFile::load(skeleton_path.clone()).unwrap();
        let body = NifFile::load(skeleton_path.with_file_name("malebody.nif")).unwrap();
        let body: Vec<[f32; 3]> =
            crate::skin_retarget::posed_body_weights(&body, &skeleton).into_iter().map(|(p, _)| p.map(|v| v as f32)).collect();
        let near = |p: [f32; 3]| body.iter().map(|b| (0..3).map(|a| (b[a] - p[a]).powi(2)).sum::<f32>().sqrt()).fold(f32::MAX, f32::min);
        let pick = |cloth_share: std::ops::RangeInclusive<f32>| {
            let points: Vec<[f32; 3]> = positions.iter().zip(&cloth).filter(|(_, c)| cloth_share.contains(*c)).map(|(p, _)| *p).collect();
            let mut distances: Vec<f32> = points.iter().map(|p| near(*p)).collect();
            distances.sort_by(f32::total_cmp);
            let lowest = points.iter().map(|p| p[2]).fold(f32::MAX, f32::min);
            (distances[distances.len() * 9 / 10], lowest)
        };
        // Unretargeted: body p90 5.35 units off, hem at z 67, skirt turned up to the chest (z 85).
        let (body_p90, hem) = pick(0.0..=0.01);
        assert!(body_p90 < 4.0 && hem < 60.0, "coat body p90 {body_p90} units off the FO4 body, hem at z {hem}");
        let (_, skirt) = pick(0.99..=1.0);
        assert!(skirt < 45.0, "the coat skirt ends at z {skirt}");
    }

    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_ryujin_sleeves_use_verified_companion_bones_without_duplicate_cloth() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let family =
            extracted().join("starfield/meshes/Clothes/outfit_ryujin_businesssuit_manager_02");
        let source = family.join("Outfit_Ryujin_BusinessSuit_Manager_UpperBody_02_F_1st.nif");
        let owner = family.join("Outfit_Ryujin_BusinessSuit_Manager_Sleeves_02_F_1st.nif");
        let dir = tempfile::tempdir().unwrap();
        let options = crate::sf_convert::SfConvertOptions {
            geometries_root: extracted().join("starfield/geometries"),
            material_path_rewriter: None,
            target_skeleton: Some(extracted().join("fo4/meshes/actors/character/_1stperson/characterassets/skeleton.nif",
            )),
            translation_maps_dir: Some(
                repo.join("crates/conversion/src/embedded/translation_maps"),
            ),
            weapon_role: None,
            cloth_companions: vec![owner],
            animation: None,
            weapon_animation: None,
        };
        let output = dir.path().join("torso_1st.nif");
        let report = crate::sf_convert::convert_starfield_nif(&source, &output, &options).unwrap();
        assert_eq!(report.skinned_shapes, 2);
        assert_eq!(report.cloth_blobs, 0);
        assert!(report.custom_cloth_bones >= 2);
        let converted = NifFile::load(output).unwrap();
        assert_eq!(converted.find_blocks("BSSkin::Instance").len(), 2);
        assert!(converted.find_blocks("BSClothExtraData").is_empty());
        for name in ["L_Cloth_Sleeve", "R_Cloth_Sleeve"] {
            let bone = converted
                .blocks
                .iter()
                .find(|block| block.get_field("Name") == Some(&NifValue::String(name.into())))
                .expect("companion simulation bone");
            assert!(converted.find_blocks("BSSkin::Instance").iter().any(|id| {
                matches!(converted.blocks[*id].get_field("Bones"), Some(NifValue::Array(bones)) if bones.contains(&NifValue::Ref(bone.block_id as i32)))
            }));
        }
        let binds = crate::skeleton_repose::collect_bind_matrices_by_name(&converted);
        let (count, total) =
            crate::skeleton_repose::skeleton_bind_consistency(&converted, &binds, 0.001);
        assert!(count > 10);
        assert_eq!(count, total);

        let mut changed = NifFile::load(source).unwrap();
        let (data_id, palette_index) = changed
            .blocks
            .iter()
            .find_map(|shape| {
                let instance =
                    reference(shape.get_field("Skin")).and_then(|id| changed.get_block(id))?;
                let names = source_bone_names(&changed, shape, instance, None).unwrap();
                let index = names.iter().position(|name| name == "L_Cloth_Sleeve")?;
                Some((reference(instance.get_field("Data")).unwrap(), index))
            })
            .unwrap();
        let NifValue::Array(binds) = changed.blocks[data_id].get_field_mut("Bone List").unwrap()
        else {
            panic!()
        };
        let NifValue::Struct(fields) = &mut binds[palette_index] else {
            panic!()
        };
        let mut bind = NifBlock::new(0, "NiNode");
        bind.fields = fields.clone();
        let mut local = local_of(&bind);
        local[0][3] += 0.01;
        set_local(&mut bind, &local);
        *fields = bind.fields;
        let changed_path = dir.path().join("changed.nif");
        changed.save(Some(changed_path.clone())).unwrap();
        let rejected = dir.path().join("rejected.nif");
        let error = crate::sf_convert::convert_starfield_nif(&changed_path, &rejected, &options)
            .unwrap_err();
        assert!(
            error.contains("cloth companion inverse bind disagrees for L_Cloth_Sleeve"),
            "{error}"
        );
        assert!(!rejected.exists());
    }

}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn starfield_seat_and_crotch_land_on_fo4s() {
        for (profile, seat, fo4_seat) in [(MALE_PROFILE, [5.0, -9.1, 59.5], 69.5), (FEMALE_PROFILE, [5.0, -9.6, 60.0], 68.0)] {
            assert!(profile.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1), "heights keep their order");
            assert!((onto_fo4_body(profile, seat)[2] - fo4_seat).abs() < 1.0);
            assert!((onto_fo4_body(profile, [0.0, 0.0, 55.0])[2] - 60.0).abs() < 1.0, "crotch");
            assert_eq!(onto_fo4_body(profile, [0.0, 0.0, 45.0])[0], 0.0, "a coat's middle does not split");
            assert_eq!(onto_fo4_body(profile, [12.0, 2.0, 5.0]), [12.0, 2.0, 5.0], "feet stay");
            assert_eq!(onto_fo4_body(profile, [3.0, -6.0, 114.0]), [3.0, -6.0, 114.0], "neck stays");
        }
    }
}
