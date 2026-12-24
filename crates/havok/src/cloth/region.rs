//! Painted region -> `ClothSetupObject` laid out like vanilla FO4 cloth: a scratch sim buffer and a
//! triangle display buffer, operators skin / move particles / simulate / bone deform / copy, states
//! Simulate and Animate, and one transform set that is also the blob's skeleton.
//!
//! The skeleton is the source mesh's skin bones. Cloth bones (skin bones outside the FO4 human
//! skeleton, or `driven_bones`) are driven by the cloth; the particles are skinned to the rest.

use serde::Deserialize;

use super::materials;
use super::rig::{self, Mat4};
use super::setup::buffer_setup::{BufferSetupObject, BufferType, TransformSetSetupObject};
use super::setup::cloth_setup::ClothSetupObject;
use super::setup::collidable_setup::{CapsuleShapeSetup, CollidableSetup};
use super::setup::mesh::{SetupMesh, SimulationSetupMesh};
use super::setup::operator_setup::{
    CopyVerticesSetup, MeshBoneDeformSetup, MoveParticlesSetup, OperatorSetupObject, SimulateSetup,
    SimulateSetupConfig, SkinSetup,
};
use super::setup::sim_cloth_setup::SimClothSetupObject;
use super::setup::types::{VertexFloatInput, VertexSelectionInput};
use super::{skeleton, topology};
use crate::error::{HavokError, HavokResult};

#[derive(Deserialize)]
struct RegionDef {
    #[serde(default)]
    name: String,
    positions: Vec<[f32; 4]>,
    triangles: Vec<[u32; 3]>,
    #[serde(default)]
    fixed_indices: Vec<usize>,
    #[serde(default)]
    normals: Vec<[f32; 3]>,
    skin: Option<RegionSkin>,
}

#[derive(Deserialize)]
struct RegionSkin {
    bones: Vec<RegionBone>,
    /// Per position: `[bone index, weight]` pairs.
    weights: Vec<Vec<(usize, f32)>>,
}

#[derive(Deserialize)]
struct RegionBone {
    name: String,
    #[serde(default = "no_parent")]
    parent: i32,
    /// Model-space bind transform, Havok column-major 4x4.
    world: [f32; 16],
}

fn no_parent() -> i32 {
    -1
}

#[derive(Deserialize, Default)]
struct Args {
    material: Option<String>,
    parent_bone: Option<String>,
    bone_rows: Option<usize>,
    bone_cols: Option<usize>,
    driven_bones: Option<Vec<String>>,
}

struct Skeleton {
    names: Vec<String>,
    parents: Vec<i32>,
    worlds: Vec<Mat4>,
}

impl Skeleton {
    fn find(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n.eq_ignore_ascii_case(name))
    }
}

/// `region_json`: `{"name", "positions": [[x,y,z,w]], "triangles": [[i,j,k]], "fixed_indices": [i],
/// "normals"?: [[x,y,z]], "skin"?: {"bones": [{"name", "parent", "world": [16]}], "weights": [[[bone, w]]]}}`.
/// `args_json`: `{"material", "parent_bone", "bone_rows", "bone_cols", "driven_bones"}`. Without cloth
/// bones in the skin, a `bone_rows` x `bone_cols` grid of `Cloth_BN_<name>_*` bones is generated; the
/// mesh must then be weighted to them for the cloth to move it.
pub fn region_generate(
    region_json: &str,
    topology_name: &str,
    args_json: &str,
) -> HavokResult<String> {
    let region: RegionDef = serde_json::from_str(region_json)
        .map_err(|e| HavokError::InvalidInput(format!("region JSON parse error: {e}")))?;
    if region.positions.is_empty() || region.triangles.is_empty() {
        return Err(HavokError::InvalidInput(
            "region must have non-empty positions and triangles".into(),
        ));
    }
    let n = region.positions.len();
    if region.triangles.iter().flatten().any(|&v| v as usize >= n) {
        return Err(HavokError::InvalidInput(
            "region triangle references a missing position".into(),
        ));
    }
    let args: Args = if args_json.trim().is_empty() {
        Args::default()
    } else {
        serde_json::from_str(args_json)
            .map_err(|e| HavokError::InvalidInput(format!("args JSON parse error: {e}")))?
    };
    let topo = topology::get_preset(topology_name)?;
    let mat = materials::get_preset(args.material.as_deref().unwrap_or(topo.default_material))?;
    let name = region.name.clone();
    let parent_bone = args.parent_bone.as_deref().unwrap_or("COM");

    let (mut skel, mut weights) = match &region.skin {
        Some(skin) => skin_skeleton(skin, n)?,
        None => (
            Skeleton {
                names: vec![parent_bone.to_string()],
                parents: vec![-1],
                worlds: vec![rig::IDENTITY],
            },
            vec![vec![(0, 1.0)]; n],
        ),
    };

    let mut driven: Vec<usize> = match &args.driven_bones {
        Some(names) => names
            .iter()
            .map(|b| {
                skel.find(b).ok_or_else(|| {
                    HavokError::InvalidInput(format!("driven bone {b:?} is not a skin bone"))
                })
            })
            .collect::<HavokResult<_>>()?,
        None => {
            let mut used: Vec<usize> = weights.iter().flatten().map(|&(b, _)| b).collect();
            used.sort_unstable();
            used.dedup();
            used.into_iter()
                .filter(|&b| !skeleton::is_fo4_human_bone(&skel.names[b]))
                .collect()
        }
    };
    if driven.is_empty() {
        let parent = skel.find(parent_bone).map_or(-1, |i| i as i32);
        let bones = skeleton::generate_bones_from_particles(
            &region.positions,
            &format!("Cloth_BN_{name}"),
            args.bone_rows.unwrap_or(4),
            args.bone_cols.unwrap_or(4),
            parent_bone,
        );
        for bone in bones {
            let mut world = rig::IDENTITY;
            (0..3).for_each(|r| world[r][3] = f64::from(bone.position[r]));
            driven.push(skel.names.len());
            skel.names.push(bone.name);
            skel.parents.push(parent);
            skel.worlds.push(world);
        }
    }
    reskin_off_driven_bones(&skel, &driven, &mut weights)?;

    let bone_weights: Vec<Vec<[f32; 2]>> = weights
        .iter()
        .map(|vw| vw.iter().map(|&(b, w)| [b as f32, w]).collect())
        .collect();
    let normals: Vec<[f32; 4]> = if region.normals.len() == n {
        region
            .normals
            .iter()
            .map(|v| [v[0], v[1], v[2], 0.0])
            .collect()
    } else {
        Vec::new()
    };
    let setup_mesh = SetupMesh {
        name: name.clone(),
        positions: region.positions.clone(),
        normals,
        triangles: region.triangles.clone(),
        bone_names: skel.names.clone(),
        bone_weights,
        ..Default::default()
    };
    let sim_mesh = SimulationSetupMesh {
        positions: region.positions.clone(),
        triangles: region.triangles.clone(),
        sim_to_render_map: (0..n as u32).map(|i| vec![i]).collect(),
        render_to_sim_map: (0..n as u32).collect(),
        source_mesh: Some(Box::new(setup_mesh.clone())),
        ..Default::default()
    };

    let mut fixed_sel = VertexSelectionInput::none();
    let mut sim_mesh = sim_mesh;
    let fixed: Vec<i32> = region
        .fixed_indices
        .iter()
        .filter(|&&i| i < n)
        .map(|&i| i as i32)
        .collect();
    if !fixed.is_empty() {
        sim_mesh
            .vertex_selection_channels
            .insert("fixed".into(), fixed);
        fixed_sel = VertexSelectionInput {
            kind: 2,
            channel_name: "fixed".into(),
        };
    }

    let sim_cloth = SimClothSetupObject {
        name: name.clone(),
        simulation_mesh: Some(sim_mesh),
        gravity: [0.0, 0.0, -686.7 * mat.gravity_factor, 0.0],
        global_damping_per_second: mat.global_damping_per_second,
        collision_tolerance: mat.collision_tolerance,
        particle_mass: VertexFloatInput::constant(mat.particle_mass),
        particle_radius: VertexFloatInput::constant(mat.particle_radius),
        particle_friction: VertexFloatInput::constant(mat.particle_friction),
        fixed_particles: fixed_sel,
        enable_transfer_motion: true,
        constraint_setups: topo.build_constraints(&name, n, &region.fixed_indices),
        collidable_setups: body_capsules(&skel),
        ..Default::default()
    };

    let sim_buffer = format!("CLOTH_{name}_SIM");
    let display_buffer = "SimBuf".to_string();
    let transform_set = "Root Transforms".to_string();
    let buffer_setups = vec![
        BufferSetupObject {
            name: sim_buffer.clone(),
            buffer_type: BufferType::SimCloth as u8,
            setup_mesh: Some(setup_mesh.clone()),
            ..Default::default()
        },
        BufferSetupObject {
            name: display_buffer.clone(),
            buffer_type: BufferType::Display as u8,
            setup_mesh: Some(setup_mesh),
            has_triangles: true,
            ..Default::default()
        },
    ];
    let transform_set_setups = vec![TransformSetSetupObject {
        name: transform_set.clone(),
        bone_names: skel.names.clone(),
        parent_indices: skel.parents.clone(),
        bind_world: skel
            .worlds
            .iter()
            .map(|m| rig::to_havok(m).try_into().unwrap())
            .collect(),
        ..Default::default()
    }];
    let operator_setups = vec![
        OperatorSetupObject::Skin(SkinSetup {
            name: "Skin Simulation".into(),
            transform_set_name: transform_set.clone(),
            output_buffer_name: sim_buffer.clone(),
            skin_normals: true,
            ..Default::default()
        }),
        OperatorSetupObject::MoveParticles(MoveParticlesSetup {
            name: "Move Particles".into(),
            sim_cloth_setup_name: name.clone(),
            display_buffer_name: sim_buffer.clone(),
        }),
        OperatorSetupObject::Simulate(SimulateSetup {
            name: "Sim".into(),
            sim_cloth_setup_name: name.clone(),
            configs: vec![SimulateSetupConfig {
                name: "default".into(),
                num_substeps: topo.num_substeps as usize,
                num_solve_iterations: topo.num_solve_iterations as usize,
                ..Default::default()
            }],
        }),
        OperatorSetupObject::MeshBoneDeform(MeshBoneDeformSetup {
            name: "Deform".into(),
            input_buffer_name: display_buffer.clone(),
            output_transform_set_name: transform_set,
            deformed_bones: driven.iter().map(|&b| skel.names[b].clone()).collect(),
            ..Default::default()
        }),
        OperatorSetupObject::CopyVertices(CopyVerticesSetup {
            name: "VertGather Op".into(),
            input_buffer_name: sim_buffer,
            output_buffer_name: display_buffer,
            copy_normals: true,
        }),
    ];
    let state_setups = vec![
        serde_json::json!({ "name": "Simulate", "operator_indices": [0, 1, 2, 3] }),
        serde_json::json!({ "name": "Animate", "operator_indices": [0, 4, 3] }),
    ];

    ClothSetupObject {
        name,
        buffer_setups,
        transform_set_setups,
        sim_cloth_setups: vec![sim_cloth],
        operator_setups,
        state_setups,
    }
    .to_json()
}

/// Skin bones reordered so parents precede children (an `hkaSkeleton` requirement), with the
/// per-position weights remapped to the new order.
fn skin_skeleton(skin: &RegionSkin, n: usize) -> HavokResult<(Skeleton, Vec<Vec<(usize, f32)>>)> {
    let count = skin.bones.len();
    if count == 0 || skin.weights.len() != n {
        return Err(HavokError::InvalidInput(format!(
            "region skin needs bones and one weight list per position ({} bones, {} weight lists, {n} positions)",
            count,
            skin.weights.len()
        )));
    }
    let parent_of = |i: usize| {
        usize::try_from(skin.bones[i].parent)
            .ok()
            .filter(|&p| p < count && p != i)
    };
    let mut order: Vec<usize> = Vec::with_capacity(count);
    let mut placed = vec![false; count];
    for start in 0..count {
        let mut chain = vec![];
        let mut cur = Some(start);
        while let Some(b) = cur.filter(|&b| !placed[b] && !chain.contains(&b)) {
            chain.push(b);
            cur = parent_of(b);
        }
        for &b in chain.iter().rev() {
            placed[b] = true;
            order.push(b);
        }
    }
    let mut new_index = vec![0usize; count];
    for (new, &old) in order.iter().enumerate() {
        new_index[old] = new;
    }
    let skel = Skeleton {
        names: order.iter().map(|&b| skin.bones[b].name.clone()).collect(),
        parents: order
            .iter()
            .map(|&b| parent_of(b).map_or(-1, |p| new_index[p] as i32))
            .collect(),
        worlds: order
            .iter()
            .map(|&b| rig::from_havok(&skin.bones[b].world))
            .collect(),
    };
    let weights = skin
        .weights
        .iter()
        .map(|vw| {
            vw.iter()
                .filter(|&&(b, w)| b < count && w > 0.0)
                .map(|&(b, w)| (new_index[b], w))
                .collect()
        })
        .collect();
    Ok((skel, weights))
}

/// Particles follow the body, so influences of driven bones move to their nearest undriven ancestor,
/// or failing that to the undriven bone whose bind origin is closest.
fn reskin_off_driven_bones(
    skel: &Skeleton,
    driven: &[usize],
    weights: &mut [Vec<(usize, f32)>],
) -> HavokResult<()> {
    let undriven: Vec<usize> = (0..skel.names.len())
        .filter(|b| !driven.contains(b))
        .collect();
    if undriven.is_empty() {
        return Err(HavokError::InvalidInput(
            "every skin bone is a cloth bone; the particles need a body bone to follow".into(),
        ));
    }
    let origin = |b: usize| {
        [
            skel.worlds[b][0][3],
            skel.worlds[b][1][3],
            skel.worlds[b][2][3],
        ]
    };
    let replacement = |b: usize| -> usize {
        let mut cur = skel.parents[b];
        while cur >= 0 {
            if !driven.contains(&(cur as usize)) {
                return cur as usize;
            }
            cur = skel.parents[cur as usize];
        }
        let o = origin(b);
        let dist = |u: usize| {
            origin(u)
                .iter()
                .zip(o)
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f64>()
        };
        *undriven
            .iter()
            .min_by(|&&a, &&c| dist(a).total_cmp(&dist(c)))
            .unwrap()
    };
    for vw in weights.iter_mut() {
        let mut merged: Vec<(usize, f32)> = Vec::new();
        for &(b, w) in vw.iter() {
            let b = if driven.contains(&b) {
                replacement(b)
            } else {
                b
            };
            match merged.iter_mut().find(|(m, _)| *m == b) {
                Some(entry) => entry.1 += w,
                None => merged.push((b, w)),
            }
        }
        if merged.is_empty() {
            merged.push((undriven[0], 1.0));
        }
        *vw = merged;
    }
    Ok(())
}

/// Body capsules in the vanilla style: each is driven by a leg or spine bone and spans to the next
/// joint, in that bone's local space (vanilla offsets are identity). Radii are the vanilla cape's.
fn body_capsules(skel: &Skeleton) -> Vec<CollidableSetup> {
    const CAPSULES: &[(&str, &[&str], &[&str], f32)] = &[
        (
            "Collidable_LLeg_Thigh",
            &["LLeg_Thigh", "LLeg_Thigh_skin"],
            &["LLeg_Calf", "LLeg_Calf_skin"],
            6.7,
        ),
        (
            "Collidable_RLeg_Thigh",
            &["RLeg_Thigh", "RLeg_Thigh_skin"],
            &["RLeg_Calf", "RLeg_Calf_skin"],
            6.6,
        ),
        (
            "Collidable_Spine",
            &["Pelvis", "Pelvis_skin"],
            &["Spine2", "Spine2_skin"],
            8.7,
        ),
        (
            "Collidable_LLeg_Calf",
            &["LLeg_Calf", "LLeg_Calf_skin"],
            &["LLeg_Foot"],
            6.4,
        ),
        (
            "Collidable_RLeg_Calf",
            &["RLeg_Calf", "RLeg_Calf_skin"],
            &["RLeg_Foot"],
            6.4,
        ),
    ];
    let first = |names: &[&str]| names.iter().find_map(|n| skel.find(n));
    CAPSULES
        .iter()
        .filter_map(|&(name, from, to, radius)| {
            let (bone, end_bone) = (first(from)?, first(to)?);
            let local = rig::invert_affine(&skel.worlds[bone])?;
            let end_world = [
                skel.worlds[end_bone][0][3],
                skel.worlds[end_bone][1][3],
                skel.worlds[end_bone][2][3],
            ];
            let end = rig::transform_point(&local, end_world);
            Some(CollidableSetup {
                name: name.to_string(),
                shape: Some(CapsuleShapeSetup {
                    start: [0.0; 4],
                    end: [end[0] as f32, end[1] as f32, end[2] as f32, 0.0],
                    big_radius: radius,
                    small_radius: radius,
                }),
                driving_bone_name: skel.names[bone].clone(),
                ..Default::default()
            })
        })
        .collect()
}
