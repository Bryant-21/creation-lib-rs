//! Starfield `BSGeometry` + external `.mesh` -> FO4 `BSTriShape` conversion, with decoded or render-derived fallback collision.
//!
//! Starfield uses metres; FO4 uses 69.99125 units per metre. Static shapes bake their transforms relative to the root,
//! weapon parts keep scaled local transforms, and skin conversion consumes raw local vertices through the source inverse
//! binds. Collision receives world-space FO4 vertices and converts them back to metres; decoded collision is already in metres.

use havok_native::math::cross;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::model::{NifBlock, NifFile, NifValue};
use crate::sf_mesh::{SfMeshData, read_sf_mesh, resolve_geometry_path};
use havok_native::collision::direct_starfield::decode_starfield_collision_with_materials;
use havok_native::collision::compound::{CompoundChild, CompoundChildKind};
use havok_native::collision::multi_body::{BodyMeta, BodyMotionType};
use havok_native::collision::{BuildOptions, MultiBodyShape, build_fo4_multi_body_collision};

const HAVOK_SCALE: f32 = 69.99125;
const FO4_STATIC_LAYER: u8 = 1;
const DEFAULT_CONVEX_RADIUS: f32 = 0.01;
const FALLBACK_COLLISION_TRIANGLE_BUDGET: usize = 16_000;
const BSX_HAVOK_FLAG: u64 = 0x02;
const BSX_ANIMATED: u64 = 0x01;
const BSX_COMPLEX: u64 = 0x08;
const BSX_ARTICULATED: u64 = 0x80;
const FO4_ANIMSTATIC_LAYER: u8 = 2;
/// FO4 CLUTTER_LARGE: collides with statics, terrain and actors; the layer Starfield's vehicle bodies use (29).
const FO4_CLUTTER_LARGE_LAYER: u8 = 29;
const VF_VERTEX: i64 = 0x0001;
const VF_UVS: i64 = 0x0002;
const VF_UV_2: i64 = 0x0004;
const VF_NORMALS: i64 = 0x0008;
const VF_TANGENTS: i64 = 0x0010;
const VF_VERTEX_COLORS: i64 = 0x0020;
const FO4_DEFAULT_SHADER_FLAGS_1: u64 = 0x8040_0201;
/// ZBuffer_Test only.
const FO4_EFFECT_SHADER_FLAGS_1: u64 = 0x8000_0000;

/// Starts the error for a Starfield NIF the FO4 output deliberately leaves out; the class follows
/// in parentheses. Callers count these as skips, not failures.
pub const NO_RENDER_GEOMETRY: &str = "sf convert: no render geometry";

/// FaceGen heads take only their shapes; `BSFaceGenNiNode::FixSkinInstances` keeps a bone the actor
/// skeleton lacks on the file's detached node, so the hair's cloth bones must fold into HEAD.
const FACEGEN_CLOTH: &str = "FO4 runs no cloth on a FaceGen head";

pub struct SfConvertOptions {
    pub geometries_root: PathBuf,
    pub material_path_rewriter: Option<Box<dyn Fn(&str) -> String + Send + Sync>>,
    pub target_skeleton: Option<PathBuf>,
    pub translation_maps_dir: Option<PathBuf>,
    pub weapon_role: Option<String>,
    pub cloth_companions: Vec<PathBuf>,
    pub animation: Option<crate::sf_anim::SfAnimationSource>,
    /// The Starfield animation subfolder whose clips play on this receiver, from its weapon record; else the clips of the NIF's
    /// own weapon folder.
    pub weapon_animation: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct SfConvertReport {
    pub shapes: u32,
    pub collision_decoded: u32,
    pub collision_fallback: u32,
    pub collision_none: u32,
    pub skinned_shapes: u32,
    pub reduced_skin_vertices: u32,
    pub max_discarded_skin_weight: f32,
    /// Starfield human rig each skinned shape was retargeted from, with its bind residual (metres).
    pub skin_rigs: Vec<(String, f64)>,
    /// Dominant FO4 bone -> (vertices, summed and maximum move from the Starfield pose, cm).
    pub skin_fit: std::collections::BTreeMap<String, (u32, f64, f64)>,
    pub rigless_skin_bones: Vec<String>,
    pub cloth_blobs: u32,
    pub custom_cloth_bones: u32,
    pub unbound_cloth_bones: u32,
    pub cloth_dropped: Vec<String>,
    pub animated_nodes: u32,
    pub sequences: u32,
    pub animation_skipped: Option<String>,
    /// Shapes of a worn model left rigid or skinned to its own nodes; in game they hang off the actor's root, not its bones.
    pub off_skeleton_shapes: Vec<String>,
    /// `.mat` files the shapes name that the source tree lacks; the shapes draw untextured.
    pub missing_materials: Vec<String>,
}

/// The target skeleton's bone names (lowercase), their world placement and the Starfield -> FO4 bone map.
struct TargetBones {
    map: crate::skin::bone_remap::SkeletonMap,
    bones: HashSet<String>,
    world: HashMap<String, crate::skeleton_repose::BindMatrix>,
}

/// Loaded on first use: most models never ask.
type TargetCell = std::cell::OnceCell<Result<Option<TargetBones>, String>>;

impl TargetBones {
    fn load(opts: &SfConvertOptions) -> Result<Option<Self>, String> {
        let (Some(skeleton), Some(maps)) = (&opts.target_skeleton, &opts.translation_maps_dir) else {
            return Ok(None);
        };
        let map = crate::skin::bone_remap::SkeletonMap::load(maps, "starfield", "fo4").map_err(|e| e.to_string())?;
        let skeleton = NifFile::load(skeleton.clone()).map_err(|e| e.to_string())?;
        let bones = skeleton
            .blocks
            .iter()
            .filter_map(|block| match block.get_field("Name") {
                Some(NifValue::String(name)) => Some(name.trim_end_matches('\0').to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        let world = crate::skeleton_repose::skeleton_world_by_name(&skeleton);
        Ok(Some(Self { map, bones, world }))
    }

    fn binds(&self, bone: &str) -> bool {
        self.bones.contains(&bone.to_ascii_lowercase())
            || self.map.lookup(bone).is_some_and(|target| self.bones.contains(&target.to_ascii_lowercase()))
    }

    fn position(&self, bone: &str) -> Option<[f64; 3]> {
        let own = bone.to_ascii_lowercase();
        let name = if self.world.contains_key(&own) { own } else { self.map.lookup(bone)?.to_ascii_lowercase() };
        self.world.get(&name).map(translation)
    }
}

fn translation(world: &crate::skeleton_repose::BindMatrix) -> [f64; 3] {
    [world[0][3], world[1][3], world[2][3]]
}

/// Whether bones at `.0` in a model (metres) span about what the same bones span at `.1` in the target skeleton (units).
/// A prop that only reuses a skeleton's bone names does not.
fn spans_match(placed: &[([f64; 3], [f64; 3])]) -> bool {
    let span = |side: fn(&([f64; 3], [f64; 3])) -> [f64; 3]| {
        let distance = |a: [f64; 3], b: [f64; 3]| (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt();
        placed.iter().flat_map(|a| placed.iter().map(move |b| distance(side(a), side(b)))).fold(0.0, f64::max)
    };
    let (model, skeleton) = (span(|pair| pair.0) * f64::from(HAVOK_SCALE), span(|pair| pair.1));
    // One bone, or bones the skeleton stacks on one point, say nothing.
    skeleton == 0.0 || (0.5..=2.0).contains(&(model / skeleton))
}

fn target_binds(target: &TargetCell, opts: &SfConvertOptions, bone: &str) -> bool {
    matches!(target.get_or_init(|| TargetBones::load(opts)), Ok(Some(target)) if target.binds(bone))
}

/// Walks up from `nif_path`'s directory looking for the extracted `geometries/` tree; generated LOD and animated-kit NIFs
/// can sit more than eight directories below the root.
pub(crate) fn default_geometries_root(nif_path: &Path) -> PathBuf {
    let Some(start) = nif_path.parent() else {
        return PathBuf::from("geometries");
    };
    let mut dir = start.to_path_buf();
    for _ in 0..32 {
        let candidate = dir.join("geometries");
        if source_vfs::is_dir(&candidate) {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        if parent == dir {
            break;
        }
        dir = parent.to_path_buf();
    }
    start.join("geometries")
}

pub fn convert_starfield_nif(
    source: &Path,
    dest: &Path,
    opts: &SfConvertOptions,
) -> Result<SfConvertReport, String> {
    let src_nif = NifFile::load(source.to_path_buf())
        .map_err(|error| format!("sf convert: failed to read {}: {error}", source.display()))?;

    let root_id = src_nif
        .header
        .footer_roots
        .first()
        .map(|id| *id as usize)
        .unwrap_or(0);

    let mut geometries: Vec<(Xform, usize)> = Vec::new();
    // Relative to the root: in game the reference's transform replaces the root's own.
    collect_geometries(
        &src_nif,
        root_id,
        identity_xform(),
        &mut geometries,
        &mut HashSet::new(),
    );
    // Starfield object-LOD tiles are weak references to LOD meshes; lodgen builds the FO4 LOD.
    if geometries.is_empty() && !src_nif.find_blocks("BSWeakReferenceNode").is_empty() {
        return Err(format!("{NO_RENDER_GEOMETRY} (object-lod)"));
    }
    let target = TargetCell::new();
    let (own_rig, namesake_rig) = skinned_to_own_nodes(&src_nif, &geometries, &target, opts)?;
    let self_rigged = opts.weapon_role.is_none() && own_rig;
    let requires_complete_geometry = opts.weapon_role.is_some()
        || geometries.iter().any(|(_, id)| {
            matches!(src_nif.blocks[*id].get_field("Skin"), Some(NifValue::Ref(id)) if *id >= 0)
        });

    let mut report = SfConvertReport::default();
    let animation = match &opts.animation {
        Some(graph) if opts.weapon_role.is_none() => {
            crate::sf_anim::load(source, &src_nif, root_id, graph).unwrap_or_else(|error| {
                report.animation_skipped = Some(error);
                None
            })
        }
        _ => None,
    };

    let mut dest_nif = NifFile::new("fo4");
    dest_nif.header.footer_roots = vec![0];
    let dest_root_id = 0usize;
    let mut scene_nodes = HashMap::new();
    // Geometry-less NIFs (markers, connect points, lights, collision-only) keep their scene.
    let preserved_scene = if opts.weapon_role.is_some()
        || animation.is_some()
        || self_rigged
        || geometries.is_empty()
    {
        let plan = if opts.weapon_role.is_some() {
            crate::sf_weapon_nodes::sf_weapon_bone_plan(&src_nif, root_id, Some(source), opts.weapon_animation.as_deref())
        } else {
            Default::default()
        };
        let (parents, nodes) =
            crate::sf_scene::preserve_weapon_scene(&src_nif, &mut dest_nif, root_id, &plan)?;
        scene_nodes = nodes;
        Some(parents)
    } else {
        None
    };

    let mut mesh_failures = Vec::new();
    let mut fallback_vertices: Vec<[f32; 3]> = Vec::new();
    let mut fallback_triangles: Vec<[u32; 3]> = Vec::new();
    let mut skin_context = None;
    // (source shape, skinned) per converted shape, and the source materials already looked up.
    let mut converted: Vec<(usize, bool)> = Vec::new();
    let mut checked_materials: Vec<String> = Vec::new();
    let materials_db = opts
        .geometries_root
        .parent()
        .map(|root| root.join("materials/materialsbeta.cdb"))
        .filter(|path| source_vfs::is_file(&path));

    for (world, block_id) in &geometries {
        let Some(block) = src_nif.get_block(*block_id) else {
            continue;
        };
        let Some(mesh_id) = external_mesh_path(block) else {
            continue;
        };
        let resolved = resolve_geometry_path(&opts.geometries_root, &mesh_id);
        let mut mesh = match read_sf_mesh(&resolved) {
            Ok(mesh) => mesh,
            Err(error) => {
                if mesh_failures.len() < 3 {
                    mesh_failures.push(format!("{}: {error}", resolved.display()));
                }
                continue;
            }
        };
        if mesh.positions.is_empty() || mesh.triangles.is_empty() {
            continue;
        }
        // FO4 multiplies vertex colours into the texture. Starfield materials mostly blend their layers by them (or ignore them),
        // so kept colours tint shapes red and green. F4FS draws a native `.mat` as Starfield does, so there they stay whenever the
        // material reads them.
        if mesh.vertex_colors.is_some()
            && let Some(db) = &materials_db
            && let Some(material) = source_shader_material_path(&src_nif, block)
            && !if rewrite_material_path(&material, &opts.material_path_rewriter).to_ascii_lowercase().ends_with(".mat") {
                materials_native::cdb_to_bgsm::starfield_material_reads_vertex_color(db, &material)
            } else {
                materials_native::cdb_to_bgsm::starfield_material_tints_by_vertex_color(db, &material)
            }
        {
            mesh.vertex_colors = None;
        }
        // Only F4FS draws a second UV set, for a native `.mat` that samples it; anywhere else it is dead weight.
        if mesh.uv2.is_some()
            && !materials_db.as_ref().zip(source_shader_material_path(&src_nif, block)).is_some_and(|(db, material)| {
                rewrite_material_path(&material, &opts.material_path_rewriter).to_ascii_lowercase().ends_with(".mat")
                    && materials_native::cdb_to_bgsm::starfield_material_samples_second_uv(db, &material)
            })
        {
            mesh.uv2 = None;
        }
        // FO4 and F4FS draw no flipbooks: the mesh would show the whole atlas, so it maps the first frame instead (a UV offset of
        // one cell is the next frame).
        if let Some(db) = &materials_db
            && let Some(material) = source_shader_material_path(&src_nif, block)
            && let Some([columns, rows]) = materials_native::cdb_to_bgsm::starfield_material_flipbook(db, &material)
        {
            for uv in &mut mesh.uvs {
                *uv = [uv[0] / columns as f32, uv[1] / rows as f32];
            }
        }

        let has_skin = mesh.bone_influences.is_some()
            || matches!(block.get_field("Skin"), Some(NifValue::Ref(id)) if *id >= 0);
        let skinned = if has_skin {
            if skin_context.is_none()
                // Weapon parts skinned to their own helper nodes bind to those nodes, not to the actor skeleton.
                && (self_rigged || opts.weapon_role.is_some() && (opts.target_skeleton.is_none() || own_rig))
            {
                let mut context = crate::sf_skin::SkinContext::weapon(&dest_nif, &src_nif, &scene_nodes)?;
                context.install_own_cloth(&mut dest_nif, &src_nif)?;
                report.cloth_blobs = context.cloth_blobs;
                report.cloth_dropped = context.cloth_dropped.clone();
                skin_context = Some(context);
            }
            if skin_context.is_none() {
                let skeleton = opts
                    .target_skeleton
                    .as_deref()
                    .ok_or("Starfield skinned geometry requires an explicit target skeleton")?;
                let maps = opts
                    .translation_maps_dir
                    .as_deref()
                    .ok_or("Starfield skinned geometry requires skeleton translation maps")?;
                skin_context = Some(crate::sf_skin::SkinContext::load(
                    &mut dest_nif,
                    skeleton,
                    maps,
                    &src_nif,
                    &opts.cloth_companions,
                    opts.geometries_root.parent().map(|root| root.join("meshes/actors/human")).as_deref(),
                    (src_nif.blocks[root_id].type_name == "BSFaceGenNiNode").then_some(FACEGEN_CLOTH),
                )?);
                let context = skin_context.as_ref().unwrap();
                report.cloth_blobs = context.cloth_blobs;
                report.custom_cloth_bones = context.custom_cloth_bones;
                report.unbound_cloth_bones = context.unbound_cloth_bones;
                report.cloth_dropped = context.cloth_dropped.clone();
            }
            let skin =
                skin_context
                    .as_ref()
                    .unwrap()
                    .convert(&src_nif, block, &mesh, &mut dest_nif)?;
            report.skinned_shapes += 1;
            report.reduced_skin_vertices += skin.reduced_vertices;
            report.max_discarded_skin_weight = report
                .max_discarded_skin_weight
                .max(skin.max_discarded_weight);
            report.skin_rigs.extend(skin.rig.clone());
            report.rigless_skin_bones.extend(skin.rigless_bones.iter().cloned());
            for (bone, (count, sum, max)) in &skin.fit {
                let entry = report.skin_fit.entry(bone.clone()).or_insert((0, 0.0, 0.0));
                entry.0 += count;
                entry.1 += sum;
                entry.2 = entry.2.max(*max);
            }
            Some(skin)
        } else {
            None
        };
        let shape_world = if preserved_scene.is_some() && !has_skin {
            identity_xform()
        } else {
            *world
        };
        let shape_id = build_bstrishape(
            &mut dest_nif,
            block,
            &mesh,
            &shape_world,
            &src_nif,
            opts,
            skinned.as_ref(),
        );
        let parent = if !has_skin {
            if let Some(scene) = &preserved_scene {
                crate::sf_scene::copy_shape_transform(block, &mut dest_nif.blocks[shape_id])?;
                *scene
                    .get(block_id)
                    .ok_or("weapon geometry has no preserved parent")?
            } else {
                dest_root_id
            }
        } else {
            dest_root_id
        };
        attach_child(&mut dest_nif, parent, shape_id);
        report.shapes += 1;
        converted.push((*block_id, has_skin));
        // Native-material runs copy every source `.mat`, so one the source tree lacks never reaches the output.
        if let Some(material) = source_shader_material_path(&src_nif, block)
            && shape_material(&dest_nif, shape_id).is_some_and(|name| name.to_ascii_lowercase().ends_with(".mat"))
        {
            let relative = material_resource_path(&material);
            if !checked_materials.contains(&relative) {
                if !opts.geometries_root.parent().is_some_and(|root| source_vfs::is_file(&root.join(&relative))) {
                    report.missing_materials.push(relative.clone());
                }
                checked_materials.push(relative);
            }
        }

        if has_skin {
            continue;
        }
        let base = fallback_vertices.len() as u32;
        for position in &mesh.positions {
            fallback_vertices.push(apply_xform(world, *position).map(|c| c * HAVOK_SCALE));
        }
        for triangle in &mesh.triangles {
            fallback_triangles.push([base + triangle[0], base + triangle[1], base + triangle[2]]);
        }
    }

    if report.shapes == 0 && !(preserved_scene.is_some() && geometries.is_empty()) {
        let detail = if geometries.is_empty() {
            "no BSGeometry blocks found".to_string()
        } else if mesh_failures.is_empty() {
            format!(
                "{} BSGeometry block(s) had no usable external mesh reference",
                geometries.len()
            )
        } else {
            format!(
                "{} BSGeometry block(s) failed external mesh reads: {}",
                geometries.len(),
                mesh_failures.join("; ")
            )
        };
        return Err(format!("sf convert: no convertible geometry: {detail}"));
    }
    if requires_complete_geometry && report.shapes as usize != geometries.len() {
        return Err(format!(
            "sf convert: incomplete Starfield weapon/outfit geometry: converted {} of {} shapes; {}",
            report.shapes,
            geometries.len(),
            mesh_failures.join("; ")
        ));
    }
    if (report.cloth_blobs as usize + report.cloth_dropped.len()) != src_nif.find_blocks("BSClothExtraData").len() {
        return Err(
            "sf convert: Starfield cloth requires a supported target skin and simulation binding"
                .into(),
        );
    }
    if opts.weapon_role.is_none() {
        // Off the target skeleton: every shape of a self-rigged model, or a rigid one beside skins.
        let off: Vec<usize> = converted
            .iter()
            .filter(|(_, skinned)| self_rigged || !*skinned && report.skinned_shapes > 0)
            .map(|(id, _)| *id)
            .collect();
        let worn = || {
            geometries.iter().any(|(_, id)| {
                crate::sf_skin::borrowed_bone_names(&src_nif, &src_nif.blocks[*id])
                    .is_some_and(|bones| bones.iter().all(|bone| target_binds(&target, opts, bone)))
            })
        };
        if !off.is_empty() && !namesake_rig && worn() {
            report.off_skeleton_shapes = off
                .iter()
                .map(|id| match src_nif.blocks[*id].get_field("Name") {
                    Some(NifValue::String(name)) => name.trim_end_matches('\0').to_string(),
                    _ => format!("block {id}"),
                })
                .collect();
        }
    }

    if let Some(animation) = &animation {
        let targets: Vec<(usize, usize)> = animation
            .moving
            .iter()
            .enumerate()
            .filter_map(|(index, target)| scene_nodes.get(&target.node).map(|out| (index, *out)))
            .collect();
        let moving: HashSet<usize> = animation.moving.iter().map(|target| target.node).collect();
        let chassis = self_rigged && is_chassis_only(&src_nif, &moving);
        let bodies = if chassis {
            install_collision(
                &src_nif,
                &mut dest_nif,
                dest_root_id,
                root_id,
                &fallback_vertices,
                &fallback_triangles,
                &mut report,
                false,
                true,
            )?;
            1
        } else {
            install_node_collisions(&src_nif, &mut dest_nif, &scene_nodes, &moving, &mut report)
        };
        crate::sf_anim::write_controllers(&mut dest_nif, dest_root_id, animation, &targets);
        report.animated_nodes = targets.len() as u32;
        report.sequences = animation.clips.len() as u32;
        // FO4 gives an animated furniture's root body no motion, and a vehicle drives on it.
        if !chassis {
            let articulated = if bodies > 1 { BSX_ARTICULATED } else { 0 };
            set_bsx_bits(&mut dest_nif, dest_root_id, BSX_ANIMATED | BSX_COMPLEX | articulated);
        }
    } else if report.skinned_shapes == 0 || own_rig {
        install_collision(
            &src_nif,
            &mut dest_nif,
            dest_root_id,
            root_id,
            &fallback_vertices,
            &fallback_triangles,
            &mut report,
            opts.weapon_role.is_some(),
            self_rigged,
        )?;
    } else {
        report.collision_none = 1;
    }

    dest_nif
        .save(Some(dest.to_path_buf()))
        .map_err(|error| format!("sf convert: failed to write {}: {error}", dest.display()))?;

    Ok(report)
}

/// Props skinned to their own scene nodes rather than to an actor skeleton: every skin bone names a node of this NIF, and
/// some bone is unknown to the target skeleton or the nodes are not laid out like it. The second flag marks the latter: a
/// model that only shares bone names with the skeleton is not worn on it.
fn skinned_to_own_nodes(
    nif: &NifFile,
    geometries: &[(Xform, usize)],
    target: &TargetCell,
    opts: &SfConvertOptions,
) -> Result<(bool, bool), String> {
    let nodes: HashSet<String> = nif
        .blocks
        .iter()
        .filter(|block| block.get_field("Children").is_some())
        .filter_map(|block| match block.get_field("Name") {
            Some(NifValue::String(name)) => Some(name.trim_end_matches('\0').to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let binds = |bone: &str| target_binds(target, opts, bone);
    let mut bones = HashSet::new();
    for (_, id) in geometries {
        let shape = &nif.blocks[*id];
        let Some(instance) = (match shape.get_field("Skin") {
            Some(NifValue::Ref(skin)) if *skin >= 0 => nif.get_block(*skin as usize),
            _ => None,
        }) else {
            continue;
        };
        match crate::sf_skin::source_bone_names(nif, shape, instance, Some(&binds)) {
            Ok(names) if !names.is_empty() => bones.extend(names.into_iter().map(|name| name.to_ascii_lowercase())),
            _ => return Ok((false, false)),
        }
    }
    if bones.is_empty() || !bones.iter().all(|bone| nodes.contains(bone)) {
        return Ok((false, false));
    }
    let Some(target) = target.get_or_init(|| TargetBones::load(opts)).as_ref().map_err(Clone::clone)? else {
        return Ok((true, false));
    };
    if bones.iter().any(|bone| !target.binds(bone)) {
        return Ok((true, false));
    }
    let own = crate::skeleton_repose::skeleton_world_by_name(nif);
    let placed: Vec<_> = bones.iter().filter_map(|bone| Some((translation(own.get(bone)?), target.position(bone)?))).collect();
    let namesake = !spans_match(&placed);
    Ok((namesake, namesake))
}

#[cfg(test)]
mod root_tests {
    use super::*;

    #[test]
    fn a_prop_reusing_skeleton_bone_names_is_not_laid_out_on_the_skeleton() {
        let turret = [([0.0, 0.0, -0.372], [0.0, -1.0, 75.0]), ([0.040, 0.0, -0.237], [0.0, 0.5, 120.0])];
        assert!(!spans_match(&turret));
        let body = [([0.0, 0.0, 1.05], [0.0, -1.0, 75.0]), ([0.0, 0.02, 1.62], [0.0, 0.5, 120.0])];
        assert!(spans_match(&body));
        assert!(spans_match(&turret[..1]), "one bone says nothing");
    }

    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_worn_parts_bind_to_the_fo4_skeleton_and_missing_materials_report() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let main = std::env::var("SF_PROBE_ROOT").map(PathBuf::from).unwrap_or(repo.clone());
        let skeleton = main.join("extracted/fo4/meshes/actors/character/characterassets/skeleton.nif");
        let fo4_bones: HashSet<String> = crate::skeleton_repose::skeleton_world_by_name(&NifFile::load(skeleton.clone()).unwrap())
            .into_keys()
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let opts = SfConvertOptions {
            geometries_root: main.join("extracted/starfield/geometries"),
            material_path_rewriter: Some(Box::new(str::to_owned)),
            target_skeleton: Some(skeleton),
            translation_maps_dir: Some(repo.join("crates/conversion/src/embedded/translation_maps")),
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let convert = |item: &str| {
            let output = dir.path().join(item.replace('/', "_"));
            let source = main.join("extracted/starfield/meshes/clothes").join(item);
            let report = convert_starfield_nif(&source, &output, &opts).unwrap_or_else(|error| panic!("{item}: {error}"));
            (report, NifFile::load(output).unwrap())
        };
        for item in [
            "spacesuit_mercenary_01/spacesuit_mercenary_backpack_01_m.nif",
            "spacesuit_facelights/spacesuit_genericfacelights_m.nif",
        ] {
            let (report, nif) = convert(item);
            assert!(report.skinned_shapes > 0, "{item}");
            assert!(report.off_skeleton_shapes.is_empty(), "{item}: {:?}", report.off_skeleton_shapes);
            assert!(report.missing_materials.is_empty(), "{item}: {:?}", report.missing_materials);
            for instance in nif.find_blocks("BSSkin::Instance") {
                let Some(NifValue::Array(bones)) = nif.blocks[instance].get_field("Bones") else { panic!("{item}") };
                for bone in bones {
                    let Some(NifValue::String(name)) = nif.blocks[usize::try_from(bone.as_i64()).unwrap()].get_field("Name") else {
                        panic!("{item}: unnamed skin bone")
                    };
                    assert!(fo4_bones.contains(&name.to_ascii_lowercase()), "{item}: skin bone {name} is not a FO4 skeleton bone");
                }
            }
        }
        let (report, _) = convert("sfbgs003/spacesuit_etes/spacesuit_etes_helmet_m.nif");
        assert!(!report.missing_materials.is_empty());
        assert!(report.missing_materials.iter().all(|path| path.starts_with("materials/") && path.ends_with(".mat")), "{:?}", report.missing_materials);

        let folder = main.join("extracted/starfield/meshes/clothes/spacesuit_mercenary_01");
        let mut worn = NifFile::load(folder.join("spacesuit_mercenary_backpack_01_m.nif")).unwrap();
        let ground = NifFile::load(folder.join("spacesuit_mercenary_backpack_01_go.nif")).unwrap();
        let meshes = ground.blocks[ground.find_blocks("BSGeometry")[1]].get_field("Meshes").unwrap().clone();
        let rigid = worn.find_blocks("BSGeometry")[1];
        worn.blocks[rigid].set_field("Meshes", meshes);
        worn.blocks[rigid].set_field("Skin", NifValue::Ref(-1));
        let Some(NifValue::String(rigid_name)) = worn.blocks[rigid].get_field("Name").cloned() else { panic!() };
        let source = dir.path().join("backpack_rigid_part.nif");
        worn.save(Some(source.clone())).unwrap();
        let report = convert_starfield_nif(&source, &dir.path().join("backpack_rigid_part_out.nif"), &opts).unwrap();
        assert_eq!(report.skinned_shapes, 1);
        assert_eq!(report.off_skeleton_shapes, [rigid_name.trim_end_matches('\0')]);
    }

    #[test]
    fn geometry_less_nifs_keep_their_scene_or_skip_as_object_lod() {
        let dir = tempfile::tempdir().unwrap();
        let opts = SfConvertOptions {
            geometries_root: dir.path().join("geometries"),
            material_path_rewriter: None,
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let mut rig = NifFile::new("starfield");
        let mut light = IndexMap::new();
        light.insert("Name".to_string(), NifValue::String("Key".into()));
        light.insert("Translation".to_string(), NifValue::Vec3([0.0, 0.0, 2.0]));
        light.insert("Dimmer".to_string(), NifValue::Float(100.0));
        let mut radius = IndexMap::new();
        for (key, value) in [("r", 0.5), ("g", 0.0), ("b", 0.0)] {
            radius.insert(key.to_string(), NifValue::Float(value));
        }
        light.insert("Specular Color".to_string(), NifValue::Struct(radius));
        let light = rig.add_block("NiPointLight", Some(light));
        attach_child(&mut rig, 0, light);
        let input = dir.path().join("rig.nif");
        rig.save(Some(input.clone())).unwrap();
        let output = dir.path().join("out.nif");
        convert_starfield_nif(&input, &output, &opts).unwrap();
        let out = NifFile::load(output).unwrap();
        let light = &out.blocks[out.find_blocks("NiPointLight")[0]];
        assert!(matches!(light.get_field("Dimmer"), Some(NifValue::Float(d)) if (*d - 1.0).abs() < 1e-6));
        let Some(NifValue::Struct(color)) = light.get_field("Specular Color") else { panic!() };
        assert!(matches!(color.get("r"), Some(NifValue::Float(r)) if (*r - 0.5 * HAVOK_SCALE as f64).abs() < 1e-3));

        let mut tile = NifFile::new("starfield");
        let weak = tile.add_block("BSWeakReferenceNode", None);
        attach_child(&mut tile, 0, weak);
        tile.save(Some(input.clone())).unwrap();
        let error = convert_starfield_nif(&input, &dir.path().join("tile.nif"), &opts).unwrap_err();
        assert_eq!(error, format!("{NO_RENDER_GEOMETRY} (object-lod)"));
    }

    /// The FO4 builder takes compressed meshes first and would reject a system that lists a polytope before one.
    #[test]
    fn polytope_before_compressed_mesh_still_attaches() {
        let polytope = MultiBodyShape::Polytope {
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        };
        let mesh = MultiBodyShape::CompressedMesh {
            vertices: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [2.0, 2.0, 0.0]],
            triangles: vec![[0, 1, 2], [1, 3, 2]],
        };
        let mut nif = NifFile::new("fo4");
        let metas = [BodyMeta::default(), BodyMeta::default()];
        attach_collision(&mut nif, 0, vec![polytope, mesh], &metas, Some(&[Some(1), Some(2)]), 0).unwrap();
        let physics = nif.find_blocks("bhkPhysicsSystem");
        let blob = crate::cloth::byte_array_to_bytes(nif.blocks[physics[0]].get_field("Binary Data").unwrap()).unwrap();
        let summary: serde_json::Value = serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
        assert_eq!(summary["bodies"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_body_sits_where_its_node_does() {
        let vec3 = |[x, y, z]: [f64; 3]| NifValue::Struct([("x", x), ("y", y), ("z", z)].map(|(k, v)| (k.to_owned(), NifValue::Float(v))).into_iter().collect());
        let mut nif = NifFile::new("starfield");
        let mut parent = 0;
        for translation in [[0.0, 4.5, 1.5], [1.0, 0.0, 0.0]] {
            let node = nif.add_block("NiNode", None);
            nif.blocks.get_mut(node).unwrap().set_field("Translation", vec3(translation));
            attach_child(&mut nif, parent, node);
            parent = node;
        }
        nif.blocks.get_mut(0).unwrap().set_field("Translation", vec3([9.0, 9.0, 9.0]));
        let collision = nif.add_block("bhkNPCollisionObject", None);
        let block = nif.blocks.get_mut(collision).unwrap();
        block.set_field("Target", NifValue::Ref(parent as i32));
        block.set_field("Data", NifValue::Ref(7));
        block.set_field("Body ID", NifValue::UInt(1));
        let mut place = body_places(&nif, 0).remove(&(7, 1)).unwrap();
        assert_eq!(place.translation, [1.0, 4.5, 1.5], "both nodes, without the root's own offset");

        place.rotation = [[0.0, 1.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        let mut mesh = MultiBodyShape::CompressedMesh { vertices: vec![[2.0, 0.0, 0.0]], triangles: vec![] };
        place_shape(&mut mesh, &place);
        let MultiBodyShape::CompressedMesh { vertices, .. } = mesh else { panic!() };
        assert_eq!(vertices, [[1.0, 6.5, 1.5]], "the mesh moves, since precombined collision ignores a body's position");
        let mut child = CompoundChild::identity_transform();
        child[0][3] = 2.0;
        let kind = CompoundChildKind::Polytope { vertices: vec![] };
        let mut compound = MultiBodyShape::Compound { children: vec![CompoundChild { transform: child, kind }] };
        place_shape(&mut compound, &place);
        let MultiBodyShape::Compound { children } = compound else { panic!() };
        assert_eq!([0, 1, 2].map(|r| children[0].transform[r][3]), vertices[0], "a compound's children land where a mesh does");
    }

    #[test]
    fn a_body_nothing_touches_is_not_written_as_a_wall() {
        assert_eq!(fo4_layer(Some(49), FO4_STATIC_LAYER), None, "the navmesh cut in a doorway");
        assert_eq!(fo4_layer(Some(12), FO4_STATIC_LAYER), Some(12), "a trigger stays one");
        assert_eq!(fo4_layer(Some(2), FO4_ANIMSTATIC_LAYER), Some(FO4_ANIMSTATIC_LAYER));
        assert_eq!(fo4_layer(None, FO4_STATIC_LAYER), Some(FO4_STATIC_LAYER));
    }

    #[test]
    fn a_compound_of_hulls_and_meshes_attaches() {
        let child = |kind| CompoundChild { transform: CompoundChild::identity_transform(), kind };
        let hull = child(CompoundChildKind::Polytope {
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        });
        let mesh = child(CompoundChildKind::CompressedMesh {
            vertices: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [2.0, 2.0, 0.0]],
            triangles: vec![[0, 1, 2], [1, 3, 2]],
        });
        let mut nif = NifFile::new("fo4");
        attach_collision(&mut nif, 0, vec![MultiBodyShape::Compound { children: vec![hull, mesh] }], &[BodyMeta::default()], None, 0)
            .unwrap();
        assert_eq!(nif.find_blocks("bhkPhysicsSystem").len(), 1);
    }

    /// FO4's `TESObjectREFR::InitHavok` gives a placed reference's cloth no skeleton root. FusionFramework hands it the ref's
    /// own 3D; the hook instantiates only cloth whose transform set names a skeleton of the blob with as many bones as transforms.
    #[test]
    #[ignore = "requires extracted Starfield and FO4 assets"]
    fn real_placed_cloth_props_keep_their_cloth() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let main = std::env::var("SF_PROBE_ROOT").map(PathBuf::from).unwrap_or(repo.clone());
        let dir = tempfile::tempdir().unwrap();
        let opts = SfConvertOptions {
            geometries_root: main.join("extracted/starfield/geometries"),
            material_path_rewriter: Some(Box::new(str::to_owned)),
            target_skeleton: Some(main.join("extracted/fo4/meshes/actors/character/characterassets/skeleton.nif")),
            translation_maps_dir: Some(repo.join("crates/conversion/src/embedded/translation_maps")),
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        for prop in ["setdressing/neon/nethanging06_cloth.nif", "architecture/city/newatlantis/signage/na_signage_flag_uc_sysdef_01_cloth.nif"] {
            let source = main.join("extracted/starfield/meshes").join(prop);
            assert_eq!(NifFile::load(source.clone()).unwrap().find_blocks("BSClothExtraData").len(), 1, "{prop}");
            let output = dir.path().join("prop.nif");
            let report = convert_starfield_nif(&source, &output, &opts).unwrap();
            assert_eq!((report.cloth_blobs, report.cloth_dropped.len()), (1, 0), "{prop}: {:?}", report.cloth_dropped);
            assert!(report.skinned_shapes > 0, "{prop}");
            let nif = NifFile::load(output).unwrap();
            assert!(!nif.find_blocks("BSSkin::Instance").is_empty(), "{prop}");
            let cloth = nif.find_blocks("BSClothExtraData");
            assert_eq!(cloth.len(), 1, "{prop}");
            let blob = crate::cloth::byte_array_to_bytes(nif.blocks[cloth[0]].get_field("Binary Data").unwrap()).unwrap();
            let objects: serde_json::Value =
                serde_json::from_str(&havok_native::api::cloth_inspect_blob_json(&blob).unwrap()).unwrap();
            let of_class = |class: &str| {
                objects["objects"].as_array().unwrap().iter().filter(|o| o["class"] == class).map(|o| o["members"].clone()).collect::<Vec<_>>()
            };
            let skeletons = of_class("hkaSkeleton");
            let sets = of_class("hclTransformSetDefinition");
            assert!(!sets.is_empty(), "{prop}");
            for set in sets {
                let name = set["name"].as_str().unwrap();
                let skeleton = skeletons
                    .iter()
                    .find(|s| name.starts_with(s["name"].as_str().unwrap_or("")))
                    .unwrap_or_else(|| panic!("{prop}: transform set {name} names no skeleton"));
                assert_eq!(set["numTransforms"].as_u64(), Some(skeleton["bones"].as_array().unwrap().len() as u64), "{prop}");
            }
        }
    }

    #[test]
    #[ignore = "requires extracted Starfield assets"]
    fn real_vertex_blend_weights_reach_only_native_materials() {
        let main = std::env::var("SF_PROBE_ROOT")
            .map(PathBuf::from)
            .unwrap_or(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
        let dir = tempfile::tempdir().unwrap();
        let native = SfConvertOptions {
            geometries_root: main.join("extracted/starfield/geometries"),
            material_path_rewriter: Some(Box::new(str::to_owned)),
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let rev8 = "ships/sfbgs004/modules/vehicle/smod/smod_vehicle_nova_rev8.nif";
        let output = dir.path().join("rev8.nif");
        convert_starfield_nif(&main.join("extracted/starfield/meshes").join(rev8), &output, &native).unwrap();
        let rover = NifFile::load(output).unwrap();
        for material in ["sfbgs004_tire01.mat", "sfbgs004_metal_painted_red.mat"] {
            let shape = rover
                .find_blocks("BSTriShape")
                .into_iter()
                .find(|&shape| {
                    let property = rover.blocks[shape].get_field("Shader Property").map(NifValue::as_i64).unwrap_or(-1);
                    usize::try_from(property).ok().and_then(|property| rover.blocks[property].get_field("Name")).is_some_and(
                        |name| matches!(name, NifValue::String(name) if name.to_ascii_lowercase().ends_with(material)),
                    )
                })
                .unwrap_or_else(|| panic!("no shape draws {material}"));
            let desc = rover.blocks[shape].get_field("Vertex Desc").map(NifValue::as_i64).unwrap_or(0);
            assert_ne!((desc >> 44) & VF_VERTEX_COLORS, 0, "{material}");
        }

        let opts = SfConvertOptions {
            geometries_root: main.join("extracted/starfield/geometries"),
            material_path_rewriter: Some(Box::new(|path: &str| path.replace(".mat", ".bgsm"))),
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let roof = "architecture/city/newatlantis/buildingparts/na_roof_unique_spaceport_inn_01.nif";
        let source = NifFile::load(main.join("extracted/starfield/meshes").join(roof)).unwrap();
        let coloured_sources = source
            .find_blocks("BSGeometry")
            .into_iter()
            .filter_map(|id| external_mesh_path(&source.blocks[id]))
            .filter(|mesh| {
                read_sf_mesh(&resolve_geometry_path(&opts.geometries_root, mesh)).is_ok_and(|mesh| mesh.vertex_colors.is_some())
            })
            .count();
        assert!(coloured_sources > 0, "the source shapes carry vertex colours");

        let output = dir.path().join("roof.nif");
        convert_starfield_nif(&main.join("extracted/starfield/meshes").join(roof), &output, &opts).unwrap();
        let nif = NifFile::load(output).unwrap();
        let shapes = nif.find_blocks("BSTriShape");
        assert!(!shapes.is_empty());
        for shape in shapes {
            let desc = nif.blocks[shape].get_field("Vertex Desc").map(NifValue::as_i64).unwrap_or(0);
            assert_eq!((desc >> 44) & VF_VERTEX_COLORS, 0, "{:?}", nif.blocks[shape].get_field("Name"));
        }
    }

    #[test]
    fn loaded_and_in_memory_transforms_place_a_point_alike() {
        let mut block = NifBlock::new(1, "BSGeometry");
        let fields = |pairs: &[(&str, f64)]| {
            NifValue::Struct(pairs.iter().map(|(k, v)| (k.to_string(), NifValue::Float(*v))).collect())
        };
        block.set_field("Translation", fields(&[("x", 0.0), ("y", 2.0), ("z", 0.0)]));
        let rotation = [("m11", 0.0), ("m21", 1.0), ("m31", 0.0), ("m12", -1.0), ("m22", 0.0), ("m32", 0.0), ("m13", 0.0), ("m23", 0.0), ("m33", 1.0)];
        block.set_field("Rotation", fields(&rotation));
        block.set_field("Scale", NifValue::Float(1.0));
        assert_eq!(apply_xform(&read_local_transform(&block), [1.0, -6.0, 0.5]), [-6.0, 1.0, 0.5]);

        block.set_field("Translation", NifValue::Vec3([0.0, 2.0, 0.0]));
        block.set_field("Rotation", NifValue::Matrix33([[0.0, 1.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]));
        assert_eq!(apply_xform(&read_local_transform(&block), [1.0, -6.0, 0.5]), [-6.0, 1.0, 0.5]);
    }

    /// The other plates sit off the root and would float at the origin; the shapes fill the record's object bounds
    /// (x -16..0 m, y -4..4 m).
    #[test]
    #[ignore = "requires extracted Starfield assets"]
    fn real_spaceport_ramp_plates_keep_their_placement() {
        let main = std::env::var("SF_PROBE_ROOT")
            .map(PathBuf::from)
            .unwrap_or(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
        let dir = tempfile::tempdir().unwrap();
        let opts = SfConvertOptions {
            geometries_root: main.join("extracted/starfield/geometries"),
            material_path_rewriter: Some(Box::new(str::to_owned)),
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let source = main.join("extracted/starfield/meshes/architecture/spaceport/tarmac/spaceport_bunker_floora_ramp_01x12_01.nif");
        let output = dir.path().join("ramp.nif");
        convert_starfield_nif(&source, &output, &opts).unwrap();
        let nif = NifFile::load(output).unwrap();
        let span = |name_prefix: &str| {
            let mut span = [[f32::MAX; 3], [f32::MIN; 3]];
            for shape in nif.find_blocks("BSTriShape") {
                let block = &nif.blocks[shape];
                let Some(NifValue::String(name)) = block.get_field("Name") else { continue };
                if !name.starts_with(name_prefix) {
                    continue;
                }
                let Some(NifValue::Array(vertices)) = block.get_field("Vertex Data") else { panic!("{name}") };
                for vertex in vertices {
                    let NifValue::Struct(fields) = vertex else { panic!() };
                    let p = crate::operations::access::vec3_lenient(fields.get("Vertex"));
                    for axis in 0..3 {
                        span[0][axis] = span[0][axis].min(p[axis] as f32 / HAVOK_SCALE);
                        span[1][axis] = span[1][axis].max(p[axis] as f32 / HAVOK_SCALE);
                    }
                }
            }
            span
        };
        let near = |got: [f32; 2], want: [f32; 2]| (got[0] - want[0]).abs() < 0.02 && (got[1] - want[1]).abs() < 0.02;
        let all = span("");
        assert!(near([all[0][0], all[1][0]], [-16.0, 0.0]) && near([all[0][1], all[1][1]], [-4.0, 4.0]), "{all:?}");
        let extension = span("landing extention");
        assert!(near([extension[0][0], extension[1][0]], [-16.0, -14.0]), "{extension:?}");
        let second_plate = span("FloorA_Ramp_01x12_003");
        assert!(near([second_plate[0][1], second_plate[1][1]], [0.0, 4.0]), "{second_plate:?}");
    }

}

// Scene-graph transform composition, in raw Starfield metres with no unit scale.

#[derive(Clone, Copy)]
struct Xform {
    translation: [f32; 3],
    rotation: [[f32; 3]; 3],
    scale: f32,
}

fn identity_xform() -> Xform {
    Xform {
        translation: [0.0; 3],
        rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        scale: 1.0,
    }
}

fn matmul3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0f32; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            out[row][col] = a[row][0] * b[0][col] + a[row][1] * b[1][col] + a[row][2] * b[2][col];
        }
    }
    out
}

fn rotate_only(rotation: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        v[0] * rotation[0][0] + v[1] * rotation[1][0] + v[2] * rotation[2][0],
        v[0] * rotation[0][1] + v[1] * rotation[1][1] + v[2] * rotation[2][1],
        v[0] * rotation[0][2] + v[1] * rotation[1][2] + v[2] * rotation[2][2],
    ]
}

fn apply_xform(xform: &Xform, local: [f32; 3]) -> [f32; 3] {
    let rotated = rotate_only(&xform.rotation, local);
    [
        rotated[0] * xform.scale + xform.translation[0],
        rotated[1] * xform.scale + xform.translation[1],
        rotated[2] * xform.scale + xform.translation[2],
    ]
}

fn combine(parent: &Xform, local: &Xform) -> Xform {
    Xform {
        rotation: matmul3(local.rotation, parent.rotation),
        scale: local.scale * parent.scale,
        translation: apply_xform(parent, local.translation),
    }
}

/// Loaded NIFs hold `Translation`/`Rotation` as `x/y/z` and `m11..m33` structs. Reading them as identity would put every
/// shape a Starfield model places off its root at the origin.
fn read_local_transform(block: &NifBlock) -> Xform {
    use crate::operations::access::{rotation_rows, vec3_lenient};
    let translation = vec3_lenient(block.get_field("Translation")).map(|c| c as f32);
    // `rotate_only` takes `rotation[i][j] == m{i+1}{j+1}`: x' = m11 x + m21 y + m31 z.
    let rotation = rotation_rows(block.get_field("Rotation")).map(|row| row.map(|c| c as f32));
    let scale = match block.get_field("Scale") {
        Some(NifValue::Float(v)) => *v as f32,
        Some(NifValue::Int(v)) => *v as f32,
        Some(NifValue::UInt(v)) => *v as f32,
        _ => 1.0,
    };
    Xform {
        translation,
        rotation,
        scale,
    }
}

fn collect_geometries(
    nif: &NifFile,
    block_id: usize,
    world: Xform,
    out: &mut Vec<(Xform, usize)>,
    visited: &mut HashSet<usize>,
) {
    if !visited.insert(block_id) {
        return;
    }
    let Some(block) = nif.get_block(block_id) else {
        return;
    };
    if block.type_name == "BSGeometry" {
        out.push((world, block_id));
        return;
    }
    let Some(NifValue::Array(children)) = block.get_field("Children") else {
        return;
    };
    for child in children {
        if let NifValue::Ref(child_id) = child
            && let Some(child_block) = usize::try_from(*child_id).ok().and_then(|id| nif.get_block(id))
        {
            let child_world = combine(&world, &read_local_transform(child_block));
            collect_geometries(nif, *child_id as usize, child_world, out, visited);
        }
    }
}

pub fn external_mesh_path(block: &NifBlock) -> Option<String> {
    let NifValue::Array(entries) = block.get_field("Meshes")? else {
        return None;
    };
    for entry in entries {
        let NifValue::Struct(fields) = entry else {
            continue;
        };
        let has_mesh = fields.get("Has Mesh").map(NifValue::as_i64).unwrap_or(0) != 0;
        if !has_mesh {
            continue;
        }
        let Some(NifValue::Struct(mesh_fields)) = fields.get("Mesh") else {
            continue;
        };
        if let Some(NifValue::String(path)) = mesh_fields.get("Mesh Path") {
            let trimmed = path.trim_end_matches('\0').trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn build_bstrishape(
    dest_nif: &mut NifFile,
    source_block: &NifBlock,
    mesh: &SfMeshData,
    world: &Xform,
    src_nif: &NifFile,
    opts: &SfConvertOptions,
    skin: Option<&crate::sf_skin::SkinnedGeometry>,
) -> usize {
    let (vertex_data, bounds_min, bounds_max) = match skin {
        Some(skin) => {
            let (tangents, bitangents) = crate::skin::pack::recompute_tangents_lengyel(
                &skin.positions,
                &skin.normals,
                &mesh.uvs,
                &mesh.triangles,
            );
            let colors = mesh.vertex_colors.as_ref().map(|colors| {
                colors
                    .iter()
                    .map(|color| color.map(|c| c as f32 / 255.0))
                    .collect::<Vec<_>>()
            });
            let data = crate::skin::pack::pack_skinned_vertex_data(
                &skin.positions,
                &skin.normals,
                &tangents,
                &bitangents,
                &mesh.uvs,
                colors.as_deref(),
                &skin.influences,
            );
            let min = std::array::from_fn(|axis| {
                skin.positions
                    .iter()
                    .map(|p| p[axis])
                    .fold(f32::INFINITY, f32::min)
            });
            let max = std::array::from_fn(|axis| {
                skin.positions
                    .iter()
                    .map(|p| p[axis])
                    .fold(f32::NEG_INFINITY, f32::max)
            });
            (data, min, max)
        }
        None => build_vertex_data(mesh, world),
    };
    let has_vertex_colors = mesh.vertex_colors.is_some();

    let center = [
        (bounds_min[0] + bounds_max[0]) * 0.5,
        (bounds_min[1] + bounds_max[1]) * 0.5,
        (bounds_min[2] + bounds_max[2]) * 0.5,
    ];
    let diagonal = [
        bounds_max[0] - bounds_min[0],
        bounds_max[1] - bounds_min[1],
        bounds_max[2] - bounds_min[2],
    ];
    let radius =
        ((diagonal[0] * diagonal[0] + diagonal[1] * diagonal[1] + diagonal[2] * diagonal[2]).sqrt()
            * 0.5) as f64;

    let mut sphere = IndexMap::new();
    sphere.insert("Center".to_string(), NifValue::Vec3(center));
    sphere.insert("Radius".to_string(), NifValue::Float(radius));

    let mut ordered = mesh.triangles.clone();
    let mut segment_specs = Vec::new();
    if let Some(segments) = skin.and_then(|skin| skin.body_segments.as_deref()) {
        // A triangle belongs to the segment most of its corners do (ties: the first corner); FO4
        // segments are contiguous triangle runs indexed by the race's geometry segment index.
        let segment_of = |t: &[u32; 3]| {
            let s = t.map(|v| segments[v as usize]);
            if s[1] == s[2] { s[1] } else { s[0] }
        };
        ordered.sort_by_key(segment_of);
        let max = ordered.iter().map(segment_of).max().unwrap_or(0);
        let mut start = 0;
        for user_index in 0..=max {
            let count = ordered.iter().filter(|t| segment_of(t) == user_index).count() as u32;
            segment_specs.push(crate::skin::segment::SegmentSpec { triangle_start: start, triangle_count: count, user_index });
            start += count;
        }
    }
    let triangles: Vec<NifValue> =
        ordered.iter().map(|t| triangle_value(t[0] as i64, t[1] as i64, t[2] as i64)).collect();

    let shader_id = build_shader(dest_nif, source_block, src_nif, opts);
    if skin.is_some() {
        let shader = &mut dest_nif.blocks[shader_id];
        let flags = match shader.get_field("Shader Flags 1:FO4") {
            Some(NifValue::UInt(flags)) => *flags,
            _ => FO4_DEFAULT_SHADER_FLAGS_1,
        };
        shader.set_field("Shader Flags 1:FO4", NifValue::UInt(flags | 2));
    }

    let shape_id =
        dest_nif.add_block(if segment_specs.is_empty() { "BSTriShape" } else { "BSSubIndexTriShape" }, None);
    if let Some(block) = dest_nif.blocks.get_mut(shape_id) {
        block.set_field(
            "Name",
            source_block
                .get_field("Name")
                .cloned()
                .unwrap_or_else(|| NifValue::String(String::new())),
        );
        // Starfield never draws editor-marker geometry (`EditorMarker:0`, `VisibilityEditorMarker:0`, `markerMesh_0000:0`); FO4
        // needs the app-culled bit or it draws the proxy.
        let editor_marker = matches!(source_block.get_field("Name"),
            Some(NifValue::String(name)) if {
                let name = name.to_ascii_lowercase();
                name.contains("editormarker") || name.starts_with("markermesh")
            });
        block.set_field("Flags", NifValue::UInt(if editor_marker { 15 } else { 14 }));
        block.set_field("Bounding Sphere", NifValue::Struct(sphere));
        block.set_field("Shader Property", NifValue::Ref(shader_id as i32));
        block.set_field(
            "Vertex Desc",
            NifValue::Int(if skin.is_some() {
                crate::skin::pack::vertex_desc_skinned(has_vertex_colors)
            } else {
                vertex_desc(has_vertex_colors, mesh.uv2.is_some())
            }),
        );
        if let Some(skin) = skin {
            block.set_field("Skin", NifValue::Ref(skin.instance as i32));
        }
        block.set_field("Num Vertices", NifValue::UInt(vertex_data.len() as u64));
        block.set_field("Num Triangles", NifValue::UInt(triangles.len() as u64));
        block.set_field("Vertex Data", NifValue::Array(vertex_data));
        block.set_field("Triangles", NifValue::Array(triangles));
        if !segment_specs.is_empty() {
            crate::skin::write_segment_specs(block, ordered.len(), &segment_specs);
        }
    }
    if dest_nif.blocks[shader_id].type_name == "BSEffectShaderProperty" {
        add_effect_alpha(dest_nif, shape_id);
    }
    shape_id
}

/// Composes each vertex's world position and multiplies by `HAVOK_SCALE` exactly once, before the bounding sphere is
/// computed from the returned min/max.
fn build_vertex_data(mesh: &SfMeshData, world: &Xform) -> (Vec<NifValue>, [f32; 3], [f32; 3]) {
    let count = mesh.positions.len();
    let (tangents, bitangents) =
        compute_tangent_space(&mesh.positions, &mesh.normals, &mesh.uvs, &mesh.triangles);

    let mut entries = Vec::with_capacity(count);
    let mut bounds_min = [f32::MAX; 3];
    let mut bounds_max = [f32::MIN; 3];

    for index in 0..count {
        let fo4_position = apply_xform(world, mesh.positions[index]).map(|c| c * HAVOK_SCALE);
        for axis in 0..3 {
            bounds_min[axis] = bounds_min[axis].min(fo4_position[axis]);
            bounds_max[axis] = bounds_max[axis].max(fo4_position[axis]);
        }

        let normal = rotate_only(
            &world.rotation,
            mesh.normals.get(index).copied().unwrap_or([0.0, 0.0, 1.0]),
        );
        let tangent = rotate_only(&world.rotation, tangents[index]);
        let bitangent = rotate_only(&world.rotation, bitangents[index]);
        let uv = mesh.uvs.get(index).copied().unwrap_or([0.0, 0.0]);

        let mut entry = IndexMap::new();
        entry.insert("Vertex".to_string(), NifValue::Vec3(fo4_position));
        entry.insert(
            "Bitangent X".to_string(),
            NifValue::Float(bitangent[0] as f64),
        );
        entry.insert("UV".to_string(), tex_coord_value(uv));
        entry.insert("Normal".to_string(), NifValue::Vec3(normal));
        entry.insert(
            "Bitangent Y".to_string(),
            NifValue::Float(bitangent[1] as f64),
        );
        entry.insert("Tangent".to_string(), NifValue::Vec3(tangent));
        entry.insert(
            "Bitangent Z".to_string(),
            NifValue::Float(bitangent[2] as f64),
        );
        if let Some(color) = mesh
            .vertex_colors
            .as_ref()
            .and_then(|colors| colors.get(index))
        {
            entry.insert(
                "Vertex Colors".to_string(),
                NifValue::Color4([
                    color[0] as f32 / 255.0,
                    color[1] as f32 / 255.0,
                    color[2] as f32 / 255.0,
                    color[3] as f32 / 255.0,
                ]),
            );
        }
        if let Some(uv2) = mesh.uv2.as_ref() {
            entry.insert("UV 2".to_string(), tex_coord_value(uv2.get(index).copied().unwrap_or([0.0, 0.0])));
        }
        entries.push(NifValue::Struct(entry));
    }

    if count == 0 {
        bounds_min = [0.0; 3];
        bounds_max = [0.0; 3];
    }
    (entries, bounds_min, bounds_max)
}

/// The second UV set goes after every primary field, so their offsets match a shape without one.
fn vertex_desc(has_vertex_colors: bool, has_second_uv: bool) -> i64 {
    let mut stride = 5;
    let mut flags = VF_VERTEX | VF_UVS | VF_NORMALS | VF_TANGENTS;
    let mut color_offset = 0;
    if has_vertex_colors {
        flags |= VF_VERTEX_COLORS;
        color_offset = stride;
        stride += 1;
    }
    let mut uv2_offset = 0;
    if has_second_uv {
        flags |= VF_UV_2;
        uv2_offset = stride;
        stride += 1;
    }
    stride | (2 << 8) | (uv2_offset << 12) | (3 << 16) | (4 << 20) | (color_offset << 24) | (flags << 44)
}

fn tex_coord_value(uv: [f32; 2]) -> NifValue {
    let mut data = IndexMap::new();
    data.insert("u".to_string(), NifValue::Float(uv[0] as f64));
    data.insert("v".to_string(), NifValue::Float(uv[1] as f64));
    NifValue::Struct(data)
}

fn triangle_value(v1: i64, v2: i64, v3: i64) -> NifValue {
    let mut data = IndexMap::new();
    data.insert("v1".to_string(), NifValue::Int(v1));
    data.insert("v2".to_string(), NifValue::Int(v2));
    data.insert("v3".to_string(), NifValue::Int(v3));
    NifValue::Struct(data)
}

/// Lengyel per-triangle tangent-space accumulation, Gram-Schmidt orthogonalized against the vertex normal.
/// Recomputed after conversion so the tangent frame agrees with the emitted positions, normals and UVs.
fn compute_tangent_space(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    triangles: &[[u32; 3]],
) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
    let count = positions.len();
    let mut accum_tangent = vec![[0.0f32; 3]; count];
    let mut accum_bitangent = vec![[0.0f32; 3]; count];

    for triangle in triangles {
        let (i0, i1, i2) = (
            triangle[0] as usize,
            triangle[1] as usize,
            triangle[2] as usize,
        );
        if i0 >= count || i1 >= count || i2 >= count {
            continue;
        }
        let (p0, p1, p2) = (positions[i0], positions[i1], positions[i2]);
        let (w0, w1, w2) = (
            uvs.get(i0).copied().unwrap_or([0.0, 0.0]),
            uvs.get(i1).copied().unwrap_or([0.0, 0.0]),
            uvs.get(i2).copied().unwrap_or([0.0, 0.0]),
        );
        let edge1 = sub3(p1, p0);
        let edge2 = sub3(p2, p0);
        let (s1, t1) = (w1[0] - w0[0], w1[1] - w0[1]);
        let (s2, t2) = (w2[0] - w0[0], w2[1] - w0[1]);
        let denom = s1 * t2 - s2 * t1;
        if denom.abs() < 1e-12 {
            continue;
        }
        let inv = 1.0 / denom;
        let sdir = scale3(sub3(scale3(edge1, t2), scale3(edge2, t1)), inv);
        let tdir = scale3(sub3(scale3(edge2, s1), scale3(edge1, s2)), inv);
        for &i in &[i0, i1, i2] {
            accum_tangent[i] = add3(accum_tangent[i], sdir);
            accum_bitangent[i] = add3(accum_bitangent[i], tdir);
        }
    }

    let mut tangents = Vec::with_capacity(count);
    let mut bitangents = Vec::with_capacity(count);
    for index in 0..count {
        let normal = normals.get(index).copied().unwrap_or([0.0, 0.0, 1.0]);
        let raw_tangent = accum_tangent[index];
        let projected = sub3(raw_tangent, scale3(normal, dot3(normal, raw_tangent)));
        let tangent = normalize3(projected).unwrap_or_else(|| arbitrary_orthogonal(normal));
        let handedness = if dot3(cross(normal, raw_tangent), accum_bitangent[index]) < 0.0 {
            -1.0
        } else {
            1.0
        };
        let bitangent = scale3(cross(normal, tangent), handedness);
        tangents.push(tangent);
        bitangents.push(bitangent);
    }
    (tangents, bitangents)
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn normalize3(v: [f32; 3]) -> Option<[f32; 3]> {
    let len = dot3(v, v).sqrt();
    if len < 1e-8 || !len.is_finite() {
        None
    } else {
        Some(scale3(v, 1.0 / len))
    }
}
fn arbitrary_orthogonal(normal: [f32; 3]) -> [f32; 3] {
    let candidate = if normal[0].abs() < 0.9 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    normalize3(sub3(candidate, scale3(normal, dot3(normal, candidate)))).unwrap_or([1.0, 0.0, 0.0])
}

fn build_shader(
    dest_nif: &mut NifFile,
    source_block: &NifBlock,
    src_nif: &NifFile,
    opts: &SfConvertOptions,
) -> usize {
    let material_path = source_shader_material_path(src_nif, source_block)
        .map(|path| rewrite_material_path(&path, &opts.material_path_rewriter))
        .unwrap_or_default();
    if material_path.to_ascii_lowercase().ends_with(".bgem") {
        let shader_id = dest_nif.add_block("BSEffectShaderProperty", None);
        populate_fo4_external_effect_defaults(&mut dest_nif.blocks[shader_id], material_path);
        return shader_id;
    }
    let shader_id = dest_nif.add_block("BSLightingShaderProperty", None);
    if let Some(block) = dest_nif.blocks.get_mut(shader_id) {
        populate_fo4_external_shader_defaults(block, material_path);
    }
    shader_id
}

fn populate_fo4_external_effect_defaults(block: &mut NifBlock, material_path: String) {
    block.set_field("Name", NifValue::String(material_path));
    block.set_field("Shader Flags 1:FO4", NifValue::UInt(FO4_EFFECT_SHADER_FLAGS_1));
    block.set_field("Shader Flags 2:FO4", NifValue::UInt(0));
    block.set_field("UV Offset", tex_coord_value([0.0, 0.0]));
    block.set_field("UV Scale", tex_coord_value([1.0, 1.0]));
    for field in ["Source Texture", "Greyscale Texture", "Env Map Texture", "Normal Texture", "Env Mask Texture"] {
        block.set_field(field, NifValue::String(String::new()));
    }
    block.set_field("Texture Clamp Mode", NifValue::UInt(3));
    block.set_field("Lighting Influence", NifValue::UInt(255));
    block.set_field("Env Map Min LOD", NifValue::UInt(0));
    block.set_field("Falloff Start Angle", NifValue::Float(1.0));
    block.set_field("Falloff Stop Angle", NifValue::Float(1.0));
    block.set_field("Falloff Start Opacity", NifValue::Float(1.0));
    block.set_field("Falloff Stop Opacity", NifValue::Float(1.0));
    block.set_field("Base Color", NifValue::Color4([1.0, 1.0, 1.0, 1.0]));
    block.set_field("Base Color Scale", NifValue::Float(1.0));
    block.set_field("Soft Falloff Depth", NifValue::Float(100.0));
    block.set_field("Environment Map Scale", NifValue::Float(1.0));
}

/// FO4 blends a BGEM only when the shape also carries an alpha property:
/// blend on, SrcAlpha / InvSrcAlpha (vanilla effect meshes use 0x00ED).
fn add_effect_alpha(dest_nif: &mut NifFile, shape_id: usize) {
    let alpha = dest_nif.add_block("NiAlphaProperty", None);
    dest_nif.blocks[alpha].set_field("Flags", NifValue::UInt(0x00ED));
    dest_nif.blocks[alpha].set_field("Threshold", NifValue::UInt(128));
    dest_nif.blocks[shape_id].set_field("Alpha Property", NifValue::Ref(alpha as i32));
}

fn populate_fo4_external_shader_defaults(block: &mut NifBlock, material_path: String) {
    block.set_field("Shader Type", NifValue::UInt(0));
    block.set_field("Name", NifValue::String(material_path));
    block.set_field(
        "Shader Flags 1:FO4",
        NifValue::UInt(FO4_DEFAULT_SHADER_FLAGS_1),
    );
    block.set_field("Shader Flags 2:FO4", NifValue::UInt(1));
    block.set_field("UV Offset", tex_coord_value([0.0, 0.0]));
    block.set_field("UV Scale", tex_coord_value([1.0, 1.0]));
    block.set_field("Texture Set", NifValue::Ref(-1));
    block.set_field("Emissive Color", NifValue::Color3([0.0, 0.0, 0.0]));
    block.set_field("Emissive Multiple", NifValue::Float(1.0));
    block.set_field("Root Material", NifValue::String(String::new()));
    block.set_field("Texture Clamp Mode", NifValue::UInt(3));
    block.set_field("Alpha", NifValue::Float(1.0));
    block.set_field("Refraction Strength", NifValue::Float(0.0));
    block.set_field("Smoothness", NifValue::Float(1.0));
    block.set_field("Specular Color", NifValue::Color3([1.0, 1.0, 1.0]));
    block.set_field("Specular Strength", NifValue::Float(1.0));
    block.set_field("Subsurface Rolloff", NifValue::Float(0.0));
    // FO4 readers gate the following Backlight field on this sentinel.
    block.set_field("Rimlight Power", NifValue::Float(f32::MAX as f64));
    block.set_field("Backlight Power", NifValue::Float(0.0));
    block.set_field("Grayscale to Palette Scale", NifValue::Float(1.0));
    block.set_field("Fresnel Power", NifValue::Float(5.0));
    block.set_field("Wetness", default_fo4_wetness());
}

fn default_fo4_wetness() -> NifValue {
    let mut fields = IndexMap::new();
    for name in [
        "Spec Scale",
        "Spec Power",
        "Min Var",
        "Env Map Scale",
        "Fresnel Power",
        "Metalness",
    ] {
        fields.insert(name.to_string(), NifValue::Float(-1.0));
    }
    NifValue::Struct(fields)
}

fn source_shader_material_path(src_nif: &NifFile, geometry: &NifBlock) -> Option<String> {
    let shader_ref = match geometry.get_field("Shader Property") {
        Some(NifValue::Ref(id)) if *id >= 0 => *id as usize,
        _ => return None,
    };
    let shader = src_nif.get_block(shader_ref)?;
    match shader.get_field("Name") {
        Some(NifValue::String(name)) => {
            let trimmed = name.trim_end_matches('\0').trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    }
}

fn shape_material(nif: &NifFile, shape_id: usize) -> Option<&str> {
    let Some(NifValue::Ref(shader)) = nif.blocks[shape_id].get_field("Shader Property") else { return None };
    match nif.get_block(usize::try_from(*shader).ok()?)?.get_field("Name") {
        Some(NifValue::String(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn material_resource_path(path: &str) -> String {
    let path = path.trim_end_matches('\0').replace('\\', "/").to_ascii_lowercase();
    // Ground-object models name `\materials\...`.
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("data/").unwrap_or(path);
    if path.starts_with("materials/") { path.to_string() } else { format!("materials/{path}") }
}

fn rewrite_material_path(
    path: &str,
    rewriter: &Option<Box<dyn Fn(&str) -> String + Send + Sync>>,
) -> String {
    rewriter
        .as_ref()
        .map_or_else(|| converted_material_path(path), |rewrite| rewrite(path))
}

pub(crate) fn converted_material_path(path: &str) -> String {
    if path.to_ascii_lowercase().ends_with(".mat") {
        format!("{}.bgsm", &path[..path.len() - 4])
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod native_material_tests {
    use super::*;

    #[test]
    fn a_bgem_material_gets_an_effect_shader_and_alpha_blending() {
        let mut src = NifFile::new("fo4");
        let source_shader = src.add_block("BSLightingShaderProperty", None);
        src.blocks[source_shader].set_field("Name", NifValue::String("Materials/Glass/G.mat".into()));
        let geometry = src.add_block("BSTriShape", None);
        src.blocks[geometry].set_field("Shader Property", NifValue::Ref(source_shader as i32));
        let opts = SfConvertOptions {
            geometries_root: PathBuf::new(),
            material_path_rewriter: Some(Box::new(|path| path.replace(".mat", ".bgem"))),
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let mut dest = NifFile::new("fo4");
        let shader = build_shader(&mut dest, &src.blocks[geometry].clone(), &src, &opts);
        assert_eq!(dest.blocks[shader].type_name, "BSEffectShaderProperty");
        assert_eq!(dest.blocks[shader].get_field("Name"), Some(&NifValue::String("Materials/Glass/G.bgem".into())));
        let shape = dest.add_block("BSTriShape", None);
        add_effect_alpha(&mut dest, shape);
        let Some(NifValue::Ref(alpha)) = dest.blocks[shape].get_field("Alpha Property") else { panic!("no alpha") };
        assert_eq!(dest.blocks[*alpha as usize].type_name, "NiAlphaProperty");
        dest.to_bytes().expect("the effect shader serializes");
    }

    #[test]
    fn a_rigid_shape_keeps_its_second_uv_set_after_the_primary_fields() {
        let mut src = NifFile::new("fo4");
        let source_shader = src.add_block("BSLightingShaderProperty", None);
        src.blocks[source_shader].set_field("Name", NifValue::String("Materials/Test/T.mat".into()));
        let geometry = src.add_block("BSTriShape", None);
        src.blocks[geometry].set_field("Shader Property", NifValue::Ref(source_shader as i32));
        let opts = SfConvertOptions {
            geometries_root: PathBuf::new(),
            material_path_rewriter: Some(Box::new(str::to_owned)),
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: None,
            weapon_animation: None,
        };
        let uv2 = [[0.25, 0.5], [0.75, 0.5], [0.25, 1.0]];
        let uv2_halves = [[0x3400u16, 0x3800], [0x3A00, 0x3800], [0x3400, 0x3C00]];
        for colors in [false, true] {
            for second in [false, true] {
                let mesh = SfMeshData {
                    positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    normals: vec![[0.0, 0.0, 1.0]; 3],
                    uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                    uv2: second.then(|| uv2.to_vec()),
                    triangles: vec![[0, 1, 2]],
                    vertex_colors: colors.then(|| vec![[255, 128, 0, 255]; 3]),
                    bone_influences: None,
                };
                let mut dest = NifFile::new("fo4");
                build_bstrishape(&mut dest, &src.blocks[geometry].clone(), &mesh, &identity_xform(), &src, &opts, None);
                let bytes = dest.to_bytes().expect("the shape serializes");
                let raw = NifFile::from_bytes_raw_arrays(&bytes, None).unwrap();
                let shape = raw.find_blocks("BSTriShape")[0];
                let desc = match raw.blocks[shape].get_field("Vertex Desc") {
                    Some(NifValue::Int(value)) => *value as u64,
                    Some(NifValue::UInt(value)) => *value,
                    other => panic!("no desc: {other:?}"),
                };
                let stride = 5 + u64::from(colors) + u64::from(second);
                assert_eq!(desc & 0xF, stride, "colors {colors} second {second}");
                assert_eq!(desc & 0xFFF_0F00, 2 << 8 | 3 << 16 | 4 << 20 | if colors { 5 << 24 } else { 0 });
                assert_eq!(desc >> 44 & 0x4 != 0, second);
                let Some(NifValue::Bytes(vertices)) = raw.blocks[shape].get_field("Vertex Data") else { panic!("no data") };
                assert_eq!(vertices.len() as u64, 3 * stride * 4);
                if second {
                    let offset = (desc >> 12 & 0xF) * 4;
                    assert_eq!(offset, (stride - 1) * 4);
                    for (vertex, expected) in uv2_halves.iter().enumerate() {
                        let at = vertex * stride as usize * 4 + offset as usize;
                        let half = |o: usize| u16::from_le_bytes([vertices[at + o], vertices[at + o + 1]]);
                        assert_eq!([half(0), half(2)], *expected);
                    }
                }
                let parsed = NifFile::from_bytes(&bytes, None).unwrap();
                let Some(NifValue::Array(data)) = parsed.blocks[shape].get_field("Vertex Data") else { panic!("no data") };
                let NifValue::Struct(first) = &data[2] else { panic!("no vertex") };
                assert_eq!(first.contains_key("UV 2"), second);
            }
        }
    }
}

fn attach_child(nif: &mut NifFile, parent_id: usize, child_id: usize) {
    let mut children: Vec<NifValue> = match nif
        .get_block(parent_id)
        .and_then(|b| b.get_field("Children"))
    {
        Some(NifValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(child_id as i32));
    let count = children.len() as u64;
    if let Some(block) = nif.blocks.get_mut(parent_id) {
        block.set_field("Children", NifValue::Array(children));
        block.set_field("Num Children", NifValue::UInt(count));
    }
}

fn parents(nif: &NifFile) -> HashMap<usize, usize> {
    let mut parent_of = HashMap::new();
    for (id, block) in nif.blocks.iter().enumerate() {
        if let Some(NifValue::Array(children)) = block.get_field("Children") {
            for child in children {
                if let NifValue::Ref(child) = child {
                    parent_of.insert(*child as usize, id);
                }
            }
        }
    }
    parent_of
}

/// (`bhkPhysicsSystem` block, body) -> its node's transform relative to the root: a Starfield body is placed by the node
/// its collision object hangs on, and a flattened model has only the root left.
fn body_places(nif: &NifFile, root_id: usize) -> HashMap<(usize, usize), Xform> {
    let parent_of = parents(nif);
    let mut places = HashMap::new();
    for block in nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject") {
        let (Some(NifValue::Ref(target)), Some(NifValue::Ref(data))) = (block.get_field("Target"), block.get_field("Data")) else {
            continue;
        };
        let body = block.get_field("Body ID").map_or(0, NifValue::as_i64) as usize;
        let (mut node, mut place) = (*target as usize, identity_xform());
        while let Some(parent) = parent_of.get(&node).filter(|_| node != root_id) {
            place = combine(&read_local_transform(&nif.blocks[node]), &place);
            node = *parent;
        }
        places.insert((*data as usize, body), place);
    }
    places
}

fn install_collision(
    src_nif: &NifFile,
    dest_nif: &mut NifFile,
    parent_id: usize,
    src_root_id: usize,
    fallback_vertices: &[[f32; 3]],
    fallback_triangles: &[[u32; 3]],
    report: &mut SfConvertReport,
    weapon: bool,
    self_rigged: bool,
) -> Result<(), String> {
    let mut decoded_shapes: Vec<MultiBodyShape> = Vec::new();
    let mut decoded_metas = Vec::new();
    let mut decoded_materials = Vec::new();
    let mut any_failure = false;
    let places = body_places(src_nif, src_root_id);

    for (system, block) in src_nif.blocks.iter().enumerate() {
        if block.type_name != "bhkPhysicsSystem" {
            continue;
        }
        let Some(binary_data) = block.get_field("Binary Data") else {
            continue;
        };
        let Some(bytes) = crate::cloth::byte_array_to_bytes(binary_data).ok() else {
            continue;
        };
        match decode_starfield_collision_with_materials(&bytes) {
            Ok((shapes, materials)) => {
                let context = crate::fo76_collision::SourceCollisionContext::new(&bytes);
                for (index, (mut shape, material)) in shapes.into_iter().zip(materials).enumerate() {
                    let mut meta = BodyMeta::default();
                    if !weapon {
                        let Some(layer) = fo4_layer(context.body_metadata(index).layer, FO4_STATIC_LAYER) else { continue };
                        meta.layer = layer;
                    }
                    if weapon {
                        let source = context.body_metadata(index);
                        meta.layer = 5;
                        meta.dynamic = Some(source.motion_type.map_or(true, |motion| motion == 2));
                        meta.motion_type = if source.motion_type == Some(1) {
                            BodyMotionType::Keyframed
                        } else {
                            BodyMotionType::Static
                        };
                        meta.body_mass = source.body_mass;
                        meta.mass_distribution = context.mass_distribution(index);
                        meta.position = source.position.unwrap_or(meta.position);
                        meta.orientation = source.orientation.unwrap_or(meta.orientation);
                        if meta.dynamic == Some(true) {
                            make_dynamic_shape_convex(&mut shape);
                        }
                    } else if self_rigged && context.body_metadata(index).motion_type == Some(2) {
                        // A dynamic body on a prop rigged to its own nodes is a vehicle chassis: parked keyframed with its real mass distribution
                        // so B21_ToTheStars can switch it to dynamic when driven.
                        let source = context.body_metadata(index);
                        meta.layer = FO4_CLUTTER_LARGE_LAYER;
                        meta.dynamic = Some(false);
                        meta.motion_type = BodyMotionType::Keyframed;
                        meta.body_mass = source.body_mass;
                        meta.mass_distribution = context.mass_distribution(index);
                        meta.position = source.position.unwrap_or(meta.position);
                        meta.orientation = source.orientation.unwrap_or(meta.orientation);
                    } else if let Some(place) = places.get(&(system, index)) {
                        place_shape(&mut shape, place);
                    }
                    decoded_metas.push(meta);
                    decoded_shapes.push(shape);
                    decoded_materials.push(material);
                }
            }
            // Not a collision payload (e.g. cloth data sharing the NIF's TAG0 slot). Absence is normal, so skip silently.
            Err(error) if error.contains("hknpPhysicsSystemData") => {}
            Err(_) => any_failure = true,
        }
    }

    if any_failure {
        if let Some(shape) = build_fallback_shape(fallback_vertices, fallback_triangles) {
            let mut shape = shape;
            let mut meta = BodyMeta::default();
            if weapon {
                make_dynamic_shape_convex(&mut shape);
                meta.layer = 5;
                meta.dynamic = Some(true);
                meta.body_mass = decoded_metas
                    .iter()
                    .filter_map(|meta| meta.body_mass)
                    .reduce(|a, b| a + b);
            }
            if attach_collision(dest_nif, parent_id, vec![shape], &[meta], None, parent_id).is_ok() {
                report.collision_fallback += 1;
                return Ok(());
            }
        }
        report.collision_none += 1;
        return if weapon {
            Err("Starfield weapon collision could not be converted or rebuilt".into())
        } else {
            Ok(())
        };
    }

    if !decoded_shapes.is_empty() {
        if let Err(error) = attach_collision(dest_nif, parent_id, decoded_shapes, &decoded_metas, Some(&decoded_materials), parent_id) {
            if weapon {
                return Err(format!("Starfield weapon physics: {error}"));
            }
        } else {
            report.collision_decoded += 1;
            return Ok(());
        }
        report.collision_none += 1;
        return Ok(());
    }

    report.collision_none += 1;
    Ok(())
}

/// The model's one body is dynamic and no sequence moves its node: a vehicle whose hatches open, not a prop with moving solids.
fn is_chassis_only(nif: &NifFile, moving: &HashSet<usize>) -> bool {
    let mut bodies = nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject");
    let (Some(body), None) = (bodies.next(), bodies.next()) else { return false };
    let (Some(NifValue::Ref(target)), Some(NifValue::Ref(data))) = (body.get_field("Target"), body.get_field("Data")) else {
        return false;
    };
    !moving.contains(&(*target as usize))
        && nif
            .get_block(*data as usize)
            .and_then(|system| system.get_field("Binary Data"))
            .and_then(|data| crate::cloth::byte_array_to_bytes(data).ok())
            .is_some_and(|bytes| crate::fo76_collision::SourceCollisionContext::new(&bytes).body_metadata(0).motion_type == Some(2))
}

/// Each source `bhkNPCollisionObject` on its own preserved node, so parts the sequences move carry their collision: bodies
/// under a moving node are keyframed on ANIMSTATIC, the rest stay static.
fn install_node_collisions(
    src_nif: &NifFile,
    dest_nif: &mut NifFile,
    scene_nodes: &HashMap<usize, usize>,
    moving: &HashSet<usize>,
    report: &mut SfConvertReport,
) -> usize {
    let parent_of = parents(src_nif);
    let moves = |mut node: usize| loop {
        if moving.contains(&node) {
            return true;
        }
        match parent_of.get(&node) {
            Some(parent) => node = *parent,
            None => return false,
        }
    };
    let mut system_users: HashMap<usize, usize> = HashMap::new();
    for block in src_nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject") {
        if let Some(NifValue::Ref(data)) = block.get_field("Data") {
            *system_users.entry(*data as usize).or_default() += 1;
        }
    }
    let mut written = 0;
    for block in src_nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject") {
        let (Some(NifValue::Ref(target)), Some(NifValue::Ref(data))) =
            (block.get_field("Target"), block.get_field("Data"))
        else {
            continue;
        };
        let (Some(out), Some(system)) =
            (scene_nodes.get(&(*target as usize)), src_nif.get_block(*data as usize))
        else {
            continue;
        };
        let decoded = system
            .get_field("Binary Data")
            .and_then(|data| crate::cloth::byte_array_to_bytes(data).ok())
            .and_then(|bytes| decode_starfield_collision_with_materials(&bytes).ok().map(|decoded| (decoded, bytes)));
        let Some(((mut shapes, mut materials), bytes)) = decoded else {
            report.collision_none += 1;
            continue;
        };
        // A system shared by several collision objects (a static base and a moving ramp) gives
        // each object only its own body.
        let mut bodies: Vec<usize> = (0..shapes.len()).collect();
        if system_users.get(&(*data as usize)).is_some_and(|users| *users > 1) {
            let body = block.get_field("Body ID").map_or(0, NifValue::as_i64) as usize;
            if body >= shapes.len() {
                report.collision_none += 1;
                continue;
            }
            shapes = vec![shapes.swap_remove(body)];
            materials = vec![materials.get(body).copied().flatten()];
            bodies = vec![body];
        }
        let keyframed = moves(*target as usize);
        let context = crate::fo76_collision::SourceCollisionContext::new(&bytes);
        let solid = if keyframed { FO4_ANIMSTATIC_LAYER } else { FO4_STATIC_LAYER };
        let layers: Vec<Option<u8>> = bodies.iter().map(|&index| fo4_layer(context.body_metadata(index).layer, solid)).collect();
        let mut kept = layers.iter().map(Option::is_some);
        shapes.retain(|_| kept.next().unwrap());
        let mut kept = layers.iter().map(Option::is_some);
        materials.retain(|_| kept.next().unwrap());
        if shapes.is_empty() {
            continue;
        }
        let metas: Vec<BodyMeta> = bodies
            .into_iter()
            .zip(layers)
            .filter_map(|(index, layer)| Some((index, layer?)))
            .map(|(index, layer)| {
                let source = context.body_metadata(index);
                BodyMeta {
                    layer,
                    motion_type: if keyframed {
                        BodyMotionType::Keyframed
                    } else {
                        BodyMotionType::Static
                    },
                    position: source.position.unwrap_or([0.0; 4]),
                    orientation: source.orientation.unwrap_or([0.0, 0.0, 0.0, 1.0]),
                    ..BodyMeta::default()
                }
            })
            .collect();
        if attach_collision(dest_nif, *out, shapes, &metas, Some(&materials), 0).is_ok() {
            report.collision_decoded += 1;
            written += 1;
        } else {
            report.collision_none += 1;
        }
    }
    written
}

/// Starfield numbers its layers as Fallout 4 does up to 56. `None` for a body nothing touches (noncollidable, navmesh cuts, and
/// Starfield's own volume, particle, sound and camera layers): written as solid, the box in a doorway shuts it for good.
fn fo4_layer(source: Option<u8>, solid: u8) -> Option<u8> {
    match source {
        Some(15 | 37 | 49 | 57..=59 | 61) => None,
        Some(layer) if crate::fo76_collision::is_non_physical_volume_layer(layer) => Some(layer),
        _ => Some(solid),
    }
}

fn make_dynamic_shape_convex(shape: &mut MultiBodyShape) {
    if let MultiBodyShape::CompressedMesh { vertices, .. } = shape {
        *shape = MultiBodyShape::Polytope {
            vertices: std::mem::take(vertices),
        };
    }
}

/// `vertices` are already the FO4-unit (post `HAVOK_SCALE`) render positions this NIF just wrote; divide by `HAVOK_SCALE`
/// exactly once for the Havok-metre space `MultiBodyShape::CompressedMesh` expects.
fn build_fallback_shape(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> Option<MultiBodyShape> {
    if vertices.is_empty() || triangles.is_empty() {
        return None;
    }
    let metre_vertices: Vec<[f32; 3]> = vertices
        .iter()
        .map(|v| v.map(|c| c / HAVOK_SCALE))
        .collect();
    let (vertices, triangles) = if triangles.len() > FALLBACK_COLLISION_TRIANGLE_BUDGET {
        let decimated = havok_native::geometry::decimate(
            &metre_vertices,
            triangles,
            FALLBACK_COLLISION_TRIANGLE_BUDGET,
        );
        (decimated.vertices, decimated.triangles)
    } else {
        (metre_vertices, triangles.to_vec())
    };
    Some(MultiBodyShape::CompressedMesh {
        vertices,
        triangles,
    })
}

/// Moves the shape itself, not its body: precombined collision places every body at its node and ignores the body's own
/// position.
fn place_shape(shape: &mut MultiBodyShape, place: &Xform) {
    let identity = identity_xform();
    if place.translation == identity.translation && place.rotation == identity.rotation && place.scale == identity.scale {
        return;
    }
    // `rotate_only` multiplies a row vector, so the column-vector matrix is the transpose.
    let matrix: [[f32; 4]; 4] = std::array::from_fn(|r| {
        std::array::from_fn(|c| match (r, c) {
            (3, 3) => 1.0,
            (3, _) => 0.0,
            (_, 3) => place.translation[r],
            _ => place.rotation[c][r] * place.scale,
        })
    });
    match shape {
        MultiBodyShape::CompressedMesh { vertices, .. } => vertices.iter_mut().for_each(|v| *v = apply_xform(place, *v)),
        MultiBodyShape::Sphere { radius, position } => {
            *radius *= place.scale;
            *position = apply_xform(place, *position);
        }
        MultiBodyShape::Compound { children } => {
            for child in children {
                let local = child.transform;
                child.transform =
                    std::array::from_fn(|r| std::array::from_fn(|c| (0..4).map(|k| matrix[r][k] * local[k][c]).sum()));
            }
        }
        MultiBodyShape::SourcePolytope { shape: hull } => {
            let kind = CompoundChildKind::SourcePolytope { shape: hull.clone() };
            *shape = MultiBodyShape::Compound { children: vec![CompoundChild { transform: matrix, kind }] };
        }
        _ => {}
    }
}

/// The plain compound builder takes children of one kind; Starfield's machines mix hulls with meshes.
fn mixed_compound(shape: MultiBodyShape) -> MultiBodyShape {
    let MultiBodyShape::Compound { children } = shape else { return shape };
    let is_mesh = |child: &CompoundChild| matches!(child.kind, CompoundChildKind::CompressedMesh { .. });
    if children.iter().all(is_mesh) || !children.iter().any(is_mesh) {
        return MultiBodyShape::Compound { children };
    }
    let single = |kind| match kind {
        CompoundChildKind::Polytope { vertices } => MultiBodyShape::Polytope { vertices },
        CompoundChildKind::SourcePolytope { shape } => MultiBodyShape::SourcePolytope { shape },
        CompoundChildKind::CompressedMesh { vertices, triangles } => MultiBodyShape::CompressedMesh { vertices, triangles },
    };
    MultiBodyShape::MixedCompound { children: children.into_iter().map(|child| (child.transform, single(child.kind))).collect() }
}

fn attach_collision(
    nif: &mut NifFile,
    parent_id: usize,
    shapes: Vec<MultiBodyShape>,
    metas: &[BodyMeta],
    materials: Option<&[Option<u32>]>,
    root_id: usize,
) -> Result<(), String> {
    if shapes.is_empty() {
        return Err("no collision shapes".to_string());
    }
    // Starfield lists bodies in any order; the FO4 builder takes compressed meshes before polytopes.
    let polytope = |shape: &MultiBodyShape| {
        matches!(shape, MultiBodyShape::Polytope { .. } | MultiBodyShape::SourcePolytope { .. })
    };
    let mut order: Vec<usize> = (0..shapes.len()).collect();
    order.sort_by_key(|&index| polytope(&shapes[index]));
    let metas: Vec<BodyMeta> = order.iter().map(|&index| metas[index]).collect();
    let materials: Option<Vec<Option<u32>>> =
        materials.map(|materials| order.iter().map(|&index| materials.get(index).copied().flatten()).collect());
    let mut slots: Vec<Option<MultiBodyShape>> = shapes.into_iter().map(Some).collect();
    let shapes: Vec<MultiBodyShape> = order.iter().map(|&index| mixed_compound(slots[index].take().unwrap())).collect();
    let options = BuildOptions {
        friction: 0.5,
        restitution: 0.4,
        layer: FO4_STATIC_LAYER,
        mass: 0.0,
        convex_radius: DEFAULT_CONVEX_RADIUS,
        materials: Vec::new(),
        user_data: None,
        body_props_raw: None,
        mass_distribution: None,
    };
    let blob = build_fo4_multi_body_collision(&shapes, &options, materials.as_deref(), Some(&metas))
        .map_err(|error| error.to_string())?;

    let physics_id = nif.add_block("bhkPhysicsSystem", None);
    if let Some(block) = nif.blocks.get_mut(physics_id) {
        block.set_field("Binary Data", crate::cloth::bytes_to_byte_array(&blob));
    }
    let collision_id = nif.add_block("bhkNPCollisionObject", None);
    if let Some(block) = nif.blocks.get_mut(collision_id) {
        block.set_field("Flags", NifValue::UInt(0x80));
        block.set_field("Target", NifValue::Ref(parent_id as i32));
        block.set_field("Data", NifValue::Ref(physics_id as i32));
        block.set_field("Body ID", NifValue::UInt(0));
    }
    if let Some(block) = nif.blocks.get_mut(parent_id) {
        block.set_field("Collision Object", NifValue::Ref(collision_id as i32));
    }
    set_bsx_bits(nif, root_id, BSX_HAVOK_FLAG);
    Ok(())
}

fn set_bsx_bits(nif: &mut NifFile, root_id: usize, bits: u64) {
    let mut extra_ids: Vec<i32> = match nif
        .get_block(root_id)
        .and_then(|b| b.get_field("Extra Data List"))
    {
        Some(NifValue::Array(items)) => items
            .iter()
            .filter_map(|value| match value {
                NifValue::Ref(id) => Some(*id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };

    for extra_id in extra_ids.iter().copied().filter(|id| *id >= 0) {
        if let Some(extra) = nif.blocks.get_mut(extra_id as usize) {
            if extra.type_name == "BSXFlags" {
                let current = extra
                    .get_field("Integer Data")
                    .map(NifValue::as_i64)
                    .unwrap_or(0) as u64;
                extra.set_field("Integer Data", NifValue::UInt(current | bits));
                return;
            }
        }
    }

    let bsx_id = nif.add_block("BSXFlags", None);
    if let Some(block) = nif.blocks.get_mut(bsx_id) {
        block.set_field("Name", NifValue::String("BSX".to_string()));
        block.set_field("Integer Data", NifValue::UInt(bits));
    }
    extra_ids.push(bsx_id as i32);
    let count = extra_ids.len() as u64;
    if let Some(block) = nif.blocks.get_mut(root_id) {
        block.set_field(
            "Extra Data List",
            NifValue::Array(extra_ids.into_iter().map(NifValue::Ref).collect()),
        );
        block.set_field("Num Extra Data List", NifValue::UInt(count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires extracted Starfield assets (STARFIELD_EXTRACTED_DIR with SFBGS047)"]
    fn a_rover_with_hatch_animations_keeps_its_chassis_on_the_root() {
        let extracted = PathBuf::from(std::env::var("STARFIELD_EXTRACTED_DIR").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("moonjumper.nif");
        let options = SfConvertOptions {
            geometries_root: extracted.join("geometries"),
            material_path_rewriter: None,
            target_skeleton: None,
            translation_maps_dir: None,
            weapon_role: None,
            cloth_companions: Vec::new(),
            animation: Some(crate::sf_anim::SfAnimationSource {
                rig: "actors/sfbgs047/rovera/characterassets/skeleton.rig".into(),
                animations: "actors/sfbgs047/rovera/animations".into(),
                open_close: false,
            }),
            weapon_animation: None,
        };
        let report = convert_starfield_nif(&extracted.join("meshes/actors/sfbgs047/rovera/mesh/moonjumper/moonjumper.nif"), &output, &options).unwrap();
        assert!(report.sequences > 0);
        let nif = NifFile::load(output).unwrap();
        let bodies = nif.find_blocks("bhkNPCollisionObject");
        assert_eq!(bodies.len(), 1);
        assert!(matches!(nif.blocks[0].get_field("Collision Object"), Some(NifValue::Ref(id)) if *id as usize == bodies[0]));
        let flags = nif.blocks[nif.find_blocks("BSXFlags")[0]].get_field("Integer Data").map(NifValue::as_i64);
        assert_eq!(flags, Some(BSX_HAVOK_FLAG as i64));
    }
}
