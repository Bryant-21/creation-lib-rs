// Bakes a `ClothSetupObject` into an `HkxFile` holding every object of a BSClothExtraData packfile,
// in ten phases (`phase0_*` .. `phase9_*`).
//
// Intra-file pointers are emitted as pending "#NNNN" object names; `resolve_pointers` rewrites them
// to `HkxValue::Pointer(Some(index))` at the end.

use std::collections::HashMap;

use crate::error::{HavokError, HavokResult};
use crate::hkx::model::{HkxFile, HkxMember, HkxObject};
use crate::hkx::types::HkxValue;

use super::rig;
use super::setup::buffer_setup::TransformSetSetupObject;
use super::setup::cloth_setup::ClothSetupObject;
use super::setup::constraint_setup::ConstraintSetupObject;
use super::setup::mesh::SimulationSetupMesh;
use super::setup::operator_setup::{MeshBoneDeformSetup, OperatorSetupObject};
use super::setup::sim_cloth_setup::SimClothSetupObject;

pub fn bake_cloth_setup(setup: &ClothSetupObject) -> HavokResult<HkxFile> {
    if setup.sim_cloth_setups.is_empty() {
        return Err(HavokError::InvalidInput(
            "bake_cloth_setup: no sim_cloth_setups — at least one is required".to_string(),
        ));
    }

    let mut ctx = BakeContext::new(setup);

    phase0_resolve_meshes(&mut ctx)?;
    phase1_particles(&mut ctx)?;
    phase2_constraints(&mut ctx)?;
    phase3_batch_constraints(&mut ctx)?;
    phase4_collidables(&mut ctx);
    phase5_buffers(&mut ctx);
    phase6_operators(&mut ctx);
    phase7_states(&mut ctx);
    phase8_transform_sets(&mut ctx);
    phase9_finalize(&mut ctx);

    let objects = resolve_pointers(ctx.objects, &ctx.name_to_index);
    let order = vanilla_object_order(&objects);
    let mut file = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects);
    file.reorder_objects_remap_pointers(order);
    Ok(file)
}

struct ConstraintBakeEntry {
    class_name: &'static str,
    constraint_name: String,
    /// (particleA, particleB, restLength, stiffness) for Standard / Stretch link constraints. For
    /// BendStiffness this only feeds batch coloring on (particleA, particleB); emission uses `bend_links`.
    links: Vec<(u16, u16, f32, f32)>,
    /// 10-field bend links, populated only for `hclBendStiffnessConstraintSet`.
    bend_links: Vec<BendLink>,
    /// For LocalRange: (particle, reference vertex, max distance, max and min normal distance)
    local_range: Vec<(u16, u16, f32, f32, f32)>,
    local_range_normal: bool,
    /// For LocalRange: stiffness scalar and shape variant
    local_range_stiffness: f32,
    local_range_shape: i32,
    /// For BendStiffness: use_rest_pose_config flag
    bend_use_rest_pose: bool,
    volume_stiffness: f32,
    /// For Opaque pass-through: raw HKX members to emit verbatim.
    opaque_members: Option<Vec<HkxMember>>,
    opaque_class_name: String,
}

/// `hclBendStiffnessConstraintSet::Link` (10 fields). Field semantics:
/// - particleA, particleB: opposing-vertex pair across a shared edge
/// - particleC, particleD: the two endpoints of the shared edge
/// - weightA..D: linear-combination coefficients for the bending vector
///   `R = pA*wA + pB*wB + pC*wC + pD*wD` (the ctor leaves all four at 0,
///   which is a no-op; topology-aware setups should compute proper weights)
/// - restCurvature: target curvature scalar (0 = flat rest pose)
/// - bendStiffness: per-link stiffness
#[derive(Debug, Clone, Copy)]
struct BendLink {
    particle_a: u16,
    particle_b: u16,
    particle_c: u16,
    particle_d: u16,
    weight_a: f32,
    weight_b: f32,
    weight_c: f32,
    weight_d: f32,
    rest_curvature: f32,
    bend_stiffness: f32,
}

struct SimClothBakeData<'a> {
    setup: &'a SimClothSetupObject,
    sim_mesh: Option<&'a SimulationSetupMesh>,
    particle_member_values: Vec<HkxValue>, // HkxValue::Object per particle
    fixed_indices: Vec<u16>,
    positions: Vec<[f32; 4]>,
    pose_object_name: String,
    constraint_entries: Vec<ConstraintBakeEntry>,
    batched_constraint_names: Vec<String>,
    collidable_names: Vec<String>,
    collidable_transform_indices: Vec<u32>,
    sim_cloth_object_name: String,
}

impl<'a> SimClothBakeData<'a> {
    fn new(setup: &'a SimClothSetupObject) -> Self {
        Self {
            setup,
            sim_mesh: None,
            particle_member_values: Vec::new(),
            fixed_indices: Vec::new(),
            positions: Vec::new(),
            pose_object_name: String::new(),
            constraint_entries: Vec::new(),
            batched_constraint_names: Vec::new(),
            collidable_names: Vec::new(),
            collidable_transform_indices: Vec::new(),
            sim_cloth_object_name: String::new(),
        }
    }
}

pub struct BakeContext<'a> {
    setup: &'a ClothSetupObject,
    objects: Vec<HkxObject>,
    counter: u32,
    /// Maps '#NNNN' name → object index for pointer resolution.
    name_to_index: HashMap<String, usize>,

    sim_cloth_data: Vec<SimClothBakeData<'a>>,

    /// Setup name to index maps for the operator, state and transform-set passes.
    buffer_name_to_idx: HashMap<String, usize>,
    transform_set_name_to_idx: HashMap<String, usize>,
    sim_cloth_name_to_idx: HashMap<String, usize>,

    buffer_object_names: Vec<String>,
    operator_object_names: Vec<String>,
    state_object_names: Vec<String>,
    transform_set_object_names: Vec<String>,
    buffer_num_vertices: Vec<u32>,
    /// Per operator, what it reads and writes (feeds the state usage records)
    operator_access: Vec<OperatorAccess>,
    /// Bone carrying the most skin weight; the sim cloths transfer its motion.
    transfer_motion_bone: Option<usize>,
}

impl<'a> BakeContext<'a> {
    fn new(setup: &'a ClothSetupObject) -> Self {
        let mut buffer_name_to_idx = HashMap::new();
        let mut transform_set_name_to_idx = HashMap::new();
        let mut sim_cloth_name_to_idx = HashMap::new();

        for (i, b) in setup.buffer_setups.iter().enumerate() {
            buffer_name_to_idx.insert(b.name.clone(), i);
        }
        for (i, t) in setup.transform_set_setups.iter().enumerate() {
            transform_set_name_to_idx.insert(t.name.clone(), i);
        }
        for (i, sc) in setup.sim_cloth_setups.iter().enumerate() {
            sim_cloth_name_to_idx.insert(sc.name.clone(), i);
        }

        let sim_cloth_data = setup
            .sim_cloth_setups
            .iter()
            .map(|sc| SimClothBakeData::new(sc))
            .collect();

        Self {
            setup,
            objects: Vec::new(),
            counter: 0,
            name_to_index: HashMap::new(),
            sim_cloth_data,
            buffer_name_to_idx,
            transform_set_name_to_idx,
            sim_cloth_name_to_idx,
            buffer_object_names: Vec::new(),
            operator_object_names: Vec::new(),
            state_object_names: Vec::new(),
            transform_set_object_names: Vec::new(),
            buffer_num_vertices: Vec::new(),
            operator_access: Vec::new(),
            transfer_motion_bone: None,
        }
    }

    fn next_name(&mut self) -> String {
        self.counter += 1;
        format!("#{:04}", self.counter)
    }

    fn add_object(&mut self, class_name: &str) -> (&mut HkxObject, String) {
        let name = self.next_name();
        let index = self.objects.len();
        self.name_to_index.insert(name.clone(), index);
        self.objects.push(HkxObject {
            name: Some(name.clone()),
            offset: 0,
            signature: 0,
            class_name: class_name.to_string(),
            members: Vec::new(),
        });
        let obj = &mut self.objects[index];
        (obj, name)
    }
}

fn add_direct(obj: &mut HkxObject, name: &str, value: HkxValue) {
    obj.members.push(HkxMember {
        name: name.to_string(),
        value,
    });
}

fn add_string(obj: &mut HkxObject, name: &str, value: &str) {
    obj.members.push(HkxMember {
        name: name.to_string(),
        value: HkxValue::String {
            value: value.to_string(),
            is_null: false,
        },
    });
}

/// `target_name` is '#NNNN' or empty (null pointer).
fn add_pointer(obj: &mut HkxObject, name: &str, target_name: String) {
    // A String value holds the name until the final pass resolves it.
    obj.members.push(HkxMember {
        name: name.to_string(),
        value: pending_ptr(target_name),
    });
}

fn add_ptr_array(obj: &mut HkxObject, name: &str, target_names: Vec<String>) {
    let items: Vec<HkxValue> = target_names.into_iter().map(pending_ptr).collect();
    obj.members.push(HkxMember {
        name: name.to_string(),
        value: HkxValue::Array(items),
    });
}

fn add_scalar_array(obj: &mut HkxObject, name: &str, values: Vec<HkxValue>) {
    obj.members.push(HkxMember {
        name: name.to_string(),
        value: HkxValue::Array(values),
    });
}

fn add_struct_array(obj: &mut HkxObject, name: &str, elements: Vec<HkxValue>) {
    obj.members.push(HkxMember {
        name: name.to_string(),
        value: HkxValue::Array(elements),
    });
}

/// Resolved by `resolve_pointers`, which converts each `PendingPtr` to `Pointer(Some(index))`.
fn pending_ptr(target_name: String) -> HkxValue {
    if target_name.is_empty() {
        HkxValue::Pointer(None)
    } else {
        HkxValue::PendingPtr(target_name)
    }
}

fn phase0_resolve_meshes(ctx: &mut BakeContext) -> HavokResult<()> {
    for scd in &mut ctx.sim_cloth_data {
        if let Some(mesh) = &scd.setup.simulation_mesh {
            if mesh.positions.len() > usize::from(u16::MAX) {
                return Err(HavokError::InvalidInput(format!(
                    "SimClothSetup {:?} has {} particles; max is {} (hkUint16 limit)",
                    scd.setup.name,
                    mesh.positions.len(),
                    u16::MAX
                )));
            }
            scd.sim_mesh = Some(mesh);
        } else {
            return Err(HavokError::InvalidInput(format!(
                "SimClothSetup {:?} has no simulation_mesh. \
                 Either provide one or build from a SetupMesh.",
                scd.setup.name
            )));
        }
    }
    Ok(())
}

fn phase1_particles(ctx: &mut BakeContext) -> HavokResult<()> {
    // Extract the needed data first: the loop also calls `add_object` on ctx.
    let n_cloths = ctx.sim_cloth_data.len();

    for ci in 0..n_cloths {
        let (_, fixed_set, positions, masses, radii, frictions) = {
            let scd = &ctx.sim_cloth_data[ci];
            let sc = scd.setup;
            let mesh = scd.sim_mesh.unwrap(); // guaranteed by phase0
            let n = mesh.positions.len();

            let mut masses =
                resolve_float_input(&sc.particle_mass, &mesh.vertex_float_channels, n, 0.02);
            let radii =
                resolve_float_input(&sc.particle_radius, &mesh.vertex_float_channels, n, 0.5);
            let frictions =
                resolve_float_input(&sc.particle_friction, &mesh.vertex_float_channels, n, 0.35);

            if sc.rescale_mass && sc.total_mass > 0.0 {
                let sum: f32 = masses.iter().sum();
                if sum > 0.0 {
                    let scale = sc.total_mass / sum;
                    for m in &mut masses {
                        *m *= scale;
                    }
                }
            }

            // kind: 0=ALL, 1=NONE, 2=CHANNEL, 3=INVERSE_CHANNEL
            let fixed_set = match sc.fixed_particles.kind {
                0 => (0..n).collect::<std::collections::HashSet<usize>>(),
                1 => std::collections::HashSet::new(),
                2 => {
                    let ch_name = &sc.fixed_particles.channel_name;
                    if let Some(ch) = mesh.vertex_selection_channels.get(ch_name) {
                        ch.iter()
                            .filter_map(|&v| usize::try_from(v).ok())
                            .filter(|&i| i < n)
                            .collect()
                    } else {
                        std::collections::HashSet::new()
                    }
                }
                3 => {
                    let ch_name = &sc.fixed_particles.channel_name;
                    if let Some(ch) = mesh.vertex_selection_channels.get(ch_name) {
                        let ch_set: std::collections::HashSet<usize> = ch
                            .iter()
                            .filter_map(|&v| usize::try_from(v).ok())
                            .filter(|&i| i < n)
                            .collect();
                        (0..n).filter(|i| !ch_set.contains(i)).collect()
                    } else {
                        (0..n).collect()
                    }
                }
                _ => std::collections::HashSet::new(),
            };

            (
                mesh,
                fixed_set,
                mesh.positions.clone(),
                masses,
                radii,
                frictions,
            )
        };

        let n = positions.len();

        // A movable particle with mass <= 0 gets inv_mass = 0, a state the validator warns about, so it is
        // promoted to the fixed set.
        let mut fixed_set = fixed_set;
        for i in 0..n {
            if !fixed_set.contains(&i) && masses[i] <= 0.0 {
                fixed_set.insert(i);
            }
        }

        let mut particle_values: Vec<HkxValue> = Vec::with_capacity(n);
        for i in 0..n {
            let pos = positions[i];
            // Vanilla FO4 stores fixed particles with mass 0 as well as invMass 0.
            let mass = if fixed_set.contains(&i) { 0.0 } else { masses[i] };
            let inv_mass = if fixed_set.contains(&i) {
                0.0f32
            } else {
                1.0 / mass
            };
            let radius_val = radii[i];
            let friction_val = frictions[i];

            let members = vec![
                HkxMember {
                    name: "mass".to_string(),
                    value: HkxValue::F32(mass),
                },
                HkxMember {
                    name: "invMass".to_string(),
                    value: HkxValue::F32(inv_mass),
                },
                HkxMember {
                    name: "radius".to_string(),
                    value: HkxValue::F32(radius_val),
                },
                HkxMember {
                    name: "friction".to_string(),
                    value: HkxValue::F32(friction_val),
                },
                HkxMember {
                    name: "position".to_string(),
                    value: HkxValue::F32List(vec![pos[0], pos[1], pos[2], pos[3]]),
                },
            ];
            particle_values.push(HkxValue::Object(members));
        }

        let pose_positions: Vec<HkxValue> = positions
            .iter()
            .map(|p| HkxValue::F32List(vec![p[0], p[1], p[2], p[3]]))
            .collect();

        let pose_name = {
            let (pose_obj, name) = ctx.add_object("hclSimClothPose");
            add_string(pose_obj, "name", "DefaultClothPose");
            add_struct_array(pose_obj, "positions", pose_positions);
            name
        };

        let mut fixed_indices: Vec<u16> = fixed_set
            .iter()
            .map(|&i| {
                u16::try_from(i).map_err(|_| {
                    HavokError::InvalidInput(format!("fixed particle index {i} exceeds u16"))
                })
            })
            .collect::<HavokResult<Vec<_>>>()?;
        fixed_indices.sort();

        let scd = &mut ctx.sim_cloth_data[ci];
        scd.particle_member_values = particle_values;
        scd.fixed_indices = fixed_indices;
        scd.positions = positions.to_vec();
        scd.pose_object_name = pose_name;
    }
    Ok(())
}

fn resolve_float_input(
    input: &super::setup::types::VertexFloatInput,
    channels: &std::collections::HashMap<String, Vec<f32>>,
    n: usize,
    default: f32,
) -> Vec<f32> {
    if input.kind == 1 {
        if let Some(ch) = channels.get(&input.channel_name) {
            let mut v = ch.clone();
            v.resize(n, default);
            return v;
        }
    }
    // CONSTANT, or the channel was not found and falls back to constant.
    let v = if input.constant_value == 0.0 && default != 0.0 {
        default
    } else {
        input.constant_value
    };
    vec![v; n]
}

fn phase2_constraints(ctx: &mut BakeContext) -> HavokResult<()> {
    let n_cloths = ctx.sim_cloth_data.len();
    for ci in 0..n_cloths {
        let entries = build_constraint_entries(&ctx.sim_cloth_data[ci])?;
        ctx.sim_cloth_data[ci].constraint_entries = entries;
    }
    Ok(())
}

fn build_constraint_entries(scd: &SimClothBakeData) -> HavokResult<Vec<ConstraintBakeEntry>> {
    let mesh = match scd.sim_mesh {
        Some(m) => m,
        None => return Ok(Vec::new()),
    };

    let mut edges: Vec<(usize, usize)> = {
        let mut edge_set = std::collections::BTreeSet::new();
        for tri in &mesh.triangles {
            let (a, b, c) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            edge_set.insert((a.min(b), a.max(b)));
            edge_set.insert((b.min(c), b.max(c)));
            edge_set.insert((a.min(c), a.max(c)));
        }
        edge_set.into_iter().collect()
    };
    edges.sort();

    let mut edge_to_tris: std::collections::BTreeMap<(usize, usize), Vec<usize>> =
        std::collections::BTreeMap::new();
    for (ti, tri) in mesh.triangles.iter().enumerate() {
        let (a, b, c) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        edge_to_tris
            .entry((a.min(b), a.max(b)))
            .or_default()
            .push(ti);
        edge_to_tris
            .entry((b.min(c), b.max(c)))
            .or_default()
            .push(ti);
        edge_to_tris
            .entry((a.min(c), a.max(c)))
            .or_default()
            .push(ti);
    }

    let n = mesh.positions.len();
    if n > usize::from(u16::MAX) + 1 {
        return Err(HavokError::InvalidInput(format!(
            "cloth mesh has {n} particles; constraint indices are u16"
        )));
    }
    let fixed_set: std::collections::HashSet<usize> =
        scd.fixed_indices.iter().map(|&i| i as usize).collect();
    let inv_mass: Vec<f32> = scd
        .particle_member_values
        .iter()
        .map(|p| match p {
            HkxValue::Object(m) => m
                .iter()
                .find(|f| f.name == "invMass")
                .and_then(|f| if let HkxValue::F32(v) = f.value { Some(v) } else { None })
                .unwrap_or(0.0),
            _ => 0.0,
        })
        .collect();

    let mut entries = Vec::new();

    for cs in &scd.setup.constraint_setups {
        match cs {
            ConstraintSetupObject::StandardLink(s) => {
                let stiffness_val = s.stiffness.constant_value;
                let links = build_edge_links(&edges, &mesh.positions, n, stiffness_val, &inv_mass);
                entries.push(ConstraintBakeEntry {
                    class_name: "hclStandardLinkConstraintSet",
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links,
                    bend_links: Vec::new(),
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: false,
                    volume_stiffness: 1.0,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::StretchLink(s) => {
                let stiffness_val = s.stiffness.constant_value;
                let links = stretch_links(&edges, &mesh.positions, n, &fixed_set, stiffness_val);
                entries.push(ConstraintBakeEntry {
                    class_name: "hclStretchLinkConstraintSet",
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links,
                    bend_links: Vec::new(),
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: false,
                    volume_stiffness: 1.0,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::BendStiffness(s) => {
                let stiffness_val = s.bend_stiffness.constant_value;
                let position = |v: usize| [mesh.positions[v][0], mesh.positions[v][1], mesh.positions[v][2]].map(f64::from);
                let mut links: Vec<(u16, u16, f32, f32)> = Vec::new();
                let mut bend_links: Vec<BendLink> = Vec::new();
                for (&(ea, eb), tris) in &edge_to_tris {
                    let [t1, t2, ..] = tris.as_slice() else { continue };
                    let (t1, t2) = (mesh.triangles[*t1].map(|v| v as usize), mesh.triangles[*t2].map(|v| v as usize));
                    // Edge a1->b1 as triangle 1 winds it, its opposite vertex A; C = b1, D = a1.
                    let Some(e) = (0..3).find(|&e| [t1[e], t1[(e + 1) % 3]] == [ea, eb] || [t1[e], t1[(e + 1) % 3]] == [eb, ea]) else { continue };
                    let (d, c, a) = (t1[e], t1[(e + 1) % 3], t1[(e + 2) % 3]);
                    let Some(&b) = t2.iter().find(|&&v| v != ea && v != eb) else { continue };
                    if a == b || a.max(b).max(c).max(d) >= n || inv_mass[a] + inv_mass[b] == 0.0 {
                        continue;
                    }
                    let (weights, rest_curvature) = bend_link_rest(position(a), position(b), position(c), position(d));
                    let total_inv: f32 = [a, b, c, d].iter().map(|&p| inv_mass[p]).sum();
                    let rest = dist3(mesh.positions[a], mesh.positions[b]);
                    let stiffness = -stiffness_val * 4.0 / total_inv;
                    links.push((a as u16, b as u16, rest, stiffness));
                    bend_links.push(BendLink {
                        particle_a: a as u16,
                        particle_b: b as u16,
                        particle_c: c as u16,
                        particle_d: d as u16,
                        weight_a: weights[0] as f32,
                        weight_b: weights[1] as f32,
                        weight_c: weights[2] as f32,
                        weight_d: weights[3] as f32,
                        rest_curvature: if s.use_rest_pose_config { rest_curvature as f32 } else { 0.0 },
                        bend_stiffness: stiffness,
                    });
                }
                entries.push(ConstraintBakeEntry {
                    class_name: "hclBendStiffnessConstraintSet",
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links,
                    bend_links,
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: s.use_rest_pose_config,
                    volume_stiffness: 1.0,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::LocalRange(s) => {
                entries.push(ConstraintBakeEntry {
                    class_name: "hclLocalRangeConstraintSet",
                    constraint_name: s.name.clone(),
                    local_range: (0..n)
                        .filter(|p| !fixed_set.contains(p))
                        .map(|p| {
                            let at = |input: &super::setup::types::VertexFloatInput| {
                                mesh.vertex_float_channels
                                    .get(&input.channel_name)
                                    .filter(|_| input.kind == 1)
                                    .and_then(|c| c.get(p).copied())
                                    .unwrap_or(input.constant_value)
                            };
                            let vertex = mesh.sim_to_render_map.get(p).and_then(|v| v.first().copied()).unwrap_or(p as u32);
                            (p as u16, vertex as u16, at(&s.maximum_distance), at(&s.max_normal_distance), at(&s.min_normal_distance))
                        })
                        .collect(),
                    local_range_normal: s.use_max_normal_distance,
                    links: Vec::new(),
                    bend_links: Vec::new(),
                    local_range_stiffness: s.stiffness,
                    local_range_shape: s.local_range_shape,
                    bend_use_rest_pose: false,
                    volume_stiffness: 1.0,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::BonePlanes(s) => {
                entries.push(ConstraintBakeEntry {
                    class_name: "hclBonePlanesConstraintSet",
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links: Vec::new(),
                    bend_links: Vec::new(),
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: false,
                    volume_stiffness: 1.0,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::Volume(s) => {
                let stiffness_val = s.stiffness.constant_value;
                entries.push(ConstraintBakeEntry {
                    // The class name is `hclVolumeConstraint` (no Set suffix).
                    class_name: "hclVolumeConstraint",
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links: Vec::new(),
                    bend_links: Vec::new(),
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: false,
                    volume_stiffness: stiffness_val,
                    opaque_members: None,
                    opaque_class_name: String::new(),
                });
            }

            ConstraintSetupObject::Opaque(s) => {
                entries.push(ConstraintBakeEntry {
                    class_name: "hclStandardLinkConstraintSet", // placeholder, overridden by opaque path
                    constraint_name: s.name.clone(),
                    local_range: Vec::new(),
                    local_range_normal: false,
                    links: Vec::new(),
                    bend_links: Vec::new(),
                    local_range_stiffness: 1.0,
                    local_range_shape: 0,
                    bend_use_rest_pose: false,
                    volume_stiffness: 1.0,
                    opaque_members: Some(s.members.clone()),
                    opaque_class_name: s.class_name.clone(),
                });
            }
        }
    }

    Ok(entries)
}

/// One link per mesh edge except fixed-fixed ones; stiffness = `k / (invMassA + invMassB)`.
fn build_edge_links(
    edges: &[(usize, usize)],
    positions: &[[f32; 4]],
    n: usize,
    stiffness: f32,
    inv_mass: &[f32],
) -> Vec<(u16, u16, f32, f32)> {
    edges
        .iter()
        .filter(|&&(a, b)| a < n && b < n && inv_mass[a] + inv_mass[b] > 0.0)
        .map(|&(a, b)| {
            let rest = dist3(positions[a], positions[b]);
            (a as u16, b as u16, rest, stiffness / (inv_mass[a] + inv_mass[b]))
        })
        .collect()
}

/// `hclStretchLinkSetupObject`: each free particle is linked (fixed, free) to the nearest fixed
/// particle reachable over the mesh's edges.
fn stretch_links(
    edges: &[(usize, usize)],
    positions: &[[f32; 4]],
    n: usize,
    fixed: &std::collections::HashSet<usize>,
    stiffness: f32,
) -> Vec<(u16, u16, f32, f32)> {
    let mut component: Vec<usize> = (0..n).collect();
    fn root(component: &mut [usize], mut v: usize) -> usize {
        while component[v] != v {
            component[v] = component[component[v]];
            v = component[v];
        }
        v
    }
    for &(a, b) in edges.iter().filter(|&&(a, b)| a < n && b < n) {
        let (ra, rb) = (root(&mut component, a), root(&mut component, b));
        component[ra] = rb;
    }
    let mut pins: Vec<usize> = fixed.iter().copied().filter(|&p| p < n).collect();
    pins.sort_unstable();
    (0..n)
        .filter(|p| !fixed.contains(p))
        .filter_map(|p| {
            let group = root(&mut component, p);
            let pin = *pins
                .iter()
                .filter(|&&q| root(&mut component, q) == group)
                .min_by(|&&x, &&y| dist3(positions[x], positions[p]).total_cmp(&dist3(positions[y], positions[p])))?;
            Some((pin as u16, p as u16, dist3(positions[pin], positions[p]), stiffness))
        })
        .collect()
}

/// `hclBendStiffnessConstraintSet` link at rest (`hclBendStiffnessSetupObject`): A and B oppose edge
/// C-D. Returns `[wA, wB, wC, wD]` and the rest curvature.
pub fn bend_link_rest(a: [f64; 3], b: [f64; 3], c: [f64; 3], d: [f64; 3]) -> ([f64; 4], f64) {
    fn sub(p: [f64; 3], q: [f64; 3]) -> [f64; 3] {
        [p[0] - q[0], p[1] - q[1], p[2] - q[2]]
    }
    fn cross(p: [f64; 3], q: [f64; 3]) -> [f64; 3] {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    }
    fn dot(p: [f64; 3], q: [f64; 3]) -> f64 {
        p[0] * q[0] + p[1] * q[1] + p[2] * q[2]
    }
    let (na, nb, nc, nd) = (
        cross(sub(a, c), sub(a, d)),
        cross(sub(b, d), sub(b, c)),
        cross(sub(c, b), sub(c, a)),
        cross(sub(a, d), sub(b, d)),
    );
    let len = |v: [f64; 3]| dot(v, v).sqrt();
    let (la, lb, lc, ld) = (len(na), len(nb), len(nc), len(nd));
    let weights = [lb / (la + lb).max(1e-12), la / (la + lb).max(1e-12), -ld / (lc + ld).max(1e-12), -lc / (lc + ld).max(1e-12)];
    let unit = |v: [f64; 3], l: f64| v.map(|c| c / l.max(1e-12));
    let (ua, ub) = (unit(na, la), unit(nb, lb));
    let sum = [ua[0] + ub[0], ua[1] + ub[1], ua[2] + ub[2]];
    let normal = unit(sum, len(sum));
    let bending: [f64; 3] = std::array::from_fn(|k| weights[0] * a[k] + weights[1] * b[k] + weights[2] * c[k] + weights[3] * d[k]);
    let base = dot(sub(d, c), sub(d, c)).max(1e-12);
    let h_ab = la * lb / base;
    (weights, -dot(bending, normal) / h_ab.max(1e-12))
}

fn phase3_batch_constraints(ctx: &mut BakeContext) -> HavokResult<()> {
    let n_cloths = ctx.sim_cloth_data.len();
    for ci in 0..n_cloths {
        let n_entries = ctx.sim_cloth_data[ci].constraint_entries.len();
        for ei in 0..n_entries {
            emit_constraint_batch(ctx, ci, ei)?;
        }
    }
    Ok(())
}

fn emit_constraint_batch(ctx: &mut BakeContext, ci: usize, ei: usize) -> HavokResult<()> {
    let class_name;
    let constraint_name;
    let has_links;
    let bend_use_rest_pose;
    let local_range_stiffness;
    let local_range_shape;
    let volume_stiffness;
    let opaque_members: Option<Vec<HkxMember>>;
    let opaque_class_name: String;
    {
        let entry = &ctx.sim_cloth_data[ci].constraint_entries[ei];
        class_name = entry.class_name;
        constraint_name = entry.constraint_name.clone();
        has_links = !entry.links.is_empty();
        bend_use_rest_pose = entry.bend_use_rest_pose;
        local_range_stiffness = entry.local_range_stiffness;
        local_range_shape = entry.local_range_shape;
        volume_stiffness = entry.volume_stiffness;
        opaque_members = entry.opaque_members.clone();
        opaque_class_name = entry.opaque_class_name.clone();
    }

    if let Some(members) = opaque_members {
        let (cset_obj, cset_name) = ctx.add_object(&opaque_class_name);
        cset_obj.members.extend(members);
        ctx.sim_cloth_data[ci]
            .batched_constraint_names
            .push(cset_name);
        return Ok(());
    }

    if class_name == "hclLocalRangeConstraintSet" {
        let entry = &ctx.sim_cloth_data[ci].constraint_entries[ei];
        let constraints: Vec<HkxValue> = entry
            .local_range
            .iter()
            .map(|&(particle, reference, max, max_normal, min_normal)| {
                HkxValue::Object(vec![
                    member("particleIndex", HkxValue::U16(particle)),
                    member("referenceVertex", HkxValue::U16(reference)),
                    member("maximumDistance", HkxValue::F32(max)),
                    member("maxNormalDistance", HkxValue::F32(max_normal)),
                    member("minNormalDistance", HkxValue::F32(min_normal)),
                ])
            })
            .collect();
        let apply_normal = entry.local_range_normal;
        let (cset_obj, cset_name) = ctx.add_object(class_name);
        add_string(cset_obj, "name", &constraint_name);
        add_struct_array(cset_obj, "localConstraints", constraints);
        add_direct(cset_obj, "referenceMeshBufferIdx", HkxValue::U32(0));
        add_direct(cset_obj, "stiffness", HkxValue::F32(local_range_stiffness));
        add_direct(cset_obj, "shapeType", HkxValue::U32(local_range_shape as u32));
        add_direct(cset_obj, "applyNormalComponent", HkxValue::Bool(apply_normal));
        ctx.sim_cloth_data[ci].batched_constraint_names.push(cset_name);
        return Ok(());
    }

    if !has_links {
        let (cset_obj, cset_name) = ctx.add_object(class_name);
        add_string(cset_obj, "name", &constraint_name);
        match class_name {
            "hclStandardLinkConstraintSet" => {
                add_struct_array(cset_obj, "links", vec![]);
                add_struct_array(cset_obj, "batches", vec![]);
            }
            "hclStretchLinkConstraintSet" => {
                add_struct_array(cset_obj, "links", vec![]);
                add_struct_array(cset_obj, "batches", vec![]);
            }
            "hclBendStiffnessConstraintSet" => {
                add_struct_array(cset_obj, "links", vec![]);
                add_struct_array(cset_obj, "batches", vec![]);
                add_direct(
                    cset_obj,
                    "useRestPoseConfig",
                    HkxValue::Bool(bend_use_rest_pose),
                );
            }
            "hclBonePlanesConstraintSet" => {
                add_struct_array(cset_obj, "perParticlePlanes", vec![]);
                add_struct_array(cset_obj, "globalPlanes", vec![]);
                add_struct_array(cset_obj, "perParticleAngles", vec![]);
            }
            "hclVolumeConstraint" => {
                // Members: m_frameDatas (FrameData[]) and m_applyDatas (ApplyData[]); per-particle stiffness lives on
                // each ApplyData. `volume_stiffness` is not propagated and both arrays are empty.
                let _ = volume_stiffness;
                add_struct_array(cset_obj, "frameDatas", vec![]);
                add_struct_array(cset_obj, "applyDatas", vec![]);
            }
            _ => {}
        }
        ctx.sim_cloth_data[ci]
            .batched_constraint_names
            .push(cset_name);
        return Ok(());
    }

    // Greedy graph coloring makes the batches. For BendStiffness the parallel `bend_links` vec is
    // permuted too, so its order tracks `links`.
    let batches = {
        let entry = &mut ctx.sim_cloth_data[ci].constraint_entries[ei];
        greedy_color_links_with_bend(&mut entry.links, &mut entry.bend_links)
    };

    // Mirrors Python's _assert_batch_disjointness.
    check_batch_disjointness(
        &batches,
        &ctx.sim_cloth_data[ci].constraint_entries[ei].links,
        class_name,
    )?;

    // BendStiffness emits the full 10-field shape; other link constraints keep the legacy 4-field shape.
    let link_structs: Vec<HkxValue> = if class_name == "hclBendStiffnessConstraintSet" {
        ctx.sim_cloth_data[ci].constraint_entries[ei]
            .bend_links
            .iter()
            .map(|link| {
                HkxValue::Object(vec![
                    HkxMember {
                        name: "particleA".to_string(),
                        value: HkxValue::U16(link.particle_a),
                    },
                    HkxMember {
                        name: "particleB".to_string(),
                        value: HkxValue::U16(link.particle_b),
                    },
                    HkxMember {
                        name: "particleC".to_string(),
                        value: HkxValue::U16(link.particle_c),
                    },
                    HkxMember {
                        name: "particleD".to_string(),
                        value: HkxValue::U16(link.particle_d),
                    },
                    HkxMember {
                        name: "weightA".to_string(),
                        value: HkxValue::F32(link.weight_a),
                    },
                    HkxMember {
                        name: "weightB".to_string(),
                        value: HkxValue::F32(link.weight_b),
                    },
                    HkxMember {
                        name: "weightC".to_string(),
                        value: HkxValue::F32(link.weight_c),
                    },
                    HkxMember {
                        name: "weightD".to_string(),
                        value: HkxValue::F32(link.weight_d),
                    },
                    HkxMember {
                        name: "restCurvature".to_string(),
                        value: HkxValue::F32(link.rest_curvature),
                    },
                    HkxMember {
                        name: "bendStiffness".to_string(),
                        value: HkxValue::F32(link.bend_stiffness),
                    },
                ])
            })
            .collect()
    } else {
        ctx.sim_cloth_data[ci].constraint_entries[ei]
            .links
            .iter()
            .map(|&(pa, pb, rest, stiffness)| {
                HkxValue::Object(vec![
                    HkxMember {
                        name: "particleA".to_string(),
                        value: HkxValue::U16(pa),
                    },
                    HkxMember {
                        name: "particleB".to_string(),
                        value: HkxValue::U16(pb),
                    },
                    HkxMember {
                        name: "restLength".to_string(),
                        value: HkxValue::F32(rest),
                    },
                    HkxMember {
                        name: "stiffness".to_string(),
                        value: HkxValue::F32(stiffness),
                    },
                ])
            })
            .collect()
    };

    let mut offset: u32 = 0;
    let batch_structs: Vec<HkxValue> = batches
        .iter()
        .map(|batch| {
            let num = batch.len() as u32;
            let v = HkxValue::Object(vec![
                HkxMember {
                    name: "startLink".to_string(),
                    value: HkxValue::U32(offset),
                },
                HkxMember {
                    name: "numLinks".to_string(),
                    value: HkxValue::U32(num),
                },
            ]);
            offset += num;
            v
        })
        .collect();

    let (cset_obj, cset_name) = ctx.add_object(class_name);
    add_string(cset_obj, "name", &constraint_name);
    add_struct_array(cset_obj, "links", link_structs);
    add_struct_array(cset_obj, "batches", batch_structs);
    if class_name == "hclBendStiffnessConstraintSet" {
        add_direct(
            cset_obj,
            "useRestPoseConfig",
            HkxValue::Bool(bend_use_rest_pose),
        );
    }

    ctx.sim_cloth_data[ci]
        .batched_constraint_names
        .push(cset_name);
    Ok(())
}

/// Also permutes a parallel `bend_links` vec in step with `links`, so the 10-field bend emission stays
/// aligned with the batch order. Left untouched when empty.
fn greedy_color_links_with_bend(
    links: &mut Vec<(u16, u16, f32, f32)>,
    bend_links: &mut Vec<BendLink>,
) -> Vec<Vec<usize>> {
    if links.is_empty() {
        return Vec::new();
    }

    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut batch_particles: Vec<std::collections::HashSet<u16>> = Vec::new();

    for (i, &(a, b, _, _)) in links.iter().enumerate() {
        let mut placed = false;
        for (bi, bp) in batch_particles.iter_mut().enumerate() {
            if !bp.contains(&a) && !bp.contains(&b) {
                batches[bi].push(i);
                bp.insert(a);
                bp.insert(b);
                placed = true;
                break;
            }
        }
        if !placed {
            let mut s = std::collections::HashSet::new();
            s.insert(a);
            s.insert(b);
            batches.push(vec![i]);
            batch_particles.push(s);
        }
    }

    let original_links = links.clone();
    let original_bend = bend_links.clone();
    let permute_bend = !original_bend.is_empty();
    debug_assert!(
        !permute_bend || original_bend.len() == original_links.len(),
        "bend_links must be parallel to links"
    );

    let mut reordered: Vec<(u16, u16, f32, f32)> = Vec::with_capacity(links.len());
    let mut reordered_bend: Vec<BendLink> = if permute_bend {
        Vec::with_capacity(bend_links.len())
    } else {
        Vec::new()
    };
    let mut new_batches: Vec<Vec<usize>> = Vec::with_capacity(batches.len());

    for batch in &batches {
        let start = reordered.len();
        for &idx in batch {
            reordered.push(original_links[idx]);
            if permute_bend {
                reordered_bend.push(original_bend[idx]);
            }
        }
        new_batches.push((start..reordered.len()).collect());
    }

    *links = reordered;
    if permute_bend {
        *bend_links = reordered_bend;
    }
    new_batches
}

/// Assigns each link to the first batch where neither particle appears. Reorders `links` in place to
/// match batch order and returns the batches as index lists into the reordered vec.
#[allow(dead_code)]
fn greedy_color_links(links: &mut Vec<(u16, u16, f32, f32)>) -> Vec<Vec<usize>> {
    if links.is_empty() {
        return Vec::new();
    }

    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut batch_particles: Vec<std::collections::HashSet<u16>> = Vec::new();

    for (i, &(a, b, _, _)) in links.iter().enumerate() {
        let mut placed = false;
        for (bi, bp) in batch_particles.iter_mut().enumerate() {
            if !bp.contains(&a) && !bp.contains(&b) {
                batches[bi].push(i);
                bp.insert(a);
                bp.insert(b);
                placed = true;
                break;
            }
        }
        if !placed {
            let mut s = std::collections::HashSet::new();
            s.insert(a);
            s.insert(b);
            batches.push(vec![i]);
            batch_particles.push(s);
        }
    }

    let original_links = links.clone();
    let mut reordered: Vec<(u16, u16, f32, f32)> = Vec::with_capacity(links.len());
    let mut new_batches: Vec<Vec<usize>> = Vec::with_capacity(batches.len());

    for batch in &batches {
        let start = reordered.len();
        for &idx in batch {
            reordered.push(original_links[idx]);
        }
        new_batches.push((start..reordered.len()).collect());
    }

    *links = reordered;
    new_batches
}

fn check_batch_disjointness(
    batches: &[Vec<usize>],
    links: &[(u16, u16, f32, f32)],
    class_name: &str,
) -> HavokResult<()> {
    for (bi, batch) in batches.iter().enumerate() {
        let mut seen: std::collections::HashSet<u16> = std::collections::HashSet::new();
        for &li in batch {
            let (a, b, _, _) = links[li];
            if seen.contains(&a) {
                return Err(HavokError::InvalidInput(format!(
                    "Constraint batch disjointness violation in {class_name} batch {bi}: \
                     particle {a} appears in multiple links"
                )));
            }
            if seen.contains(&b) {
                return Err(HavokError::InvalidInput(format!(
                    "Constraint batch disjointness violation in {class_name} batch {bi}: \
                     particle {b} appears in multiple links"
                )));
            }
            seen.insert(a);
            seen.insert(b);
        }
    }
    Ok(())
}

fn phase4_collidables(ctx: &mut BakeContext) {
    let n_cloths = ctx.sim_cloth_data.len();
    for ci in 0..n_cloths {
        let n_cols = ctx.sim_cloth_data[ci].setup.collidable_setups.len();
        for coli in 0..n_cols {
            let (
                capsule_shape,
                tapered_shape,
                name,
                pinch_enabled,
                pinch_priority,
                pinch_radius,
                bone_name,
            ) = {
                let col_setup = &ctx.sim_cloth_data[ci].setup.collidable_setups[coli];
                (
                    col_setup.shape.clone(),
                    col_setup.tapered_shape.clone(),
                    col_setup.name.clone(),
                    col_setup.pinch_detection_enabled,
                    col_setup.pinch_detection_priority,
                    col_setup.pinch_detection_radius,
                    col_setup.driving_bone_name.clone(),
                )
            };

            let shape_name = if let Some(tc) = tapered_shape {
                emit_tapered_capsule_shape(ctx, &tc)
            } else {
                let shape = capsule_shape.unwrap_or_default();
                emit_capsule_shape(ctx, &shape)
            };

            let ts_idx = ctx.sim_cloth_data[ci].setup.collidable_transform_set_index as usize;
            let transform_set = ctx.setup.transform_set_setups.get(ts_idx);
            let ti = resolve_bone_index(&bone_name, transform_set);
            // The shape is in bone space; vanilla records the bone's bind transform here.
            let bind = transform_set_binds(transform_set)
                .and_then(|w| w.get(ti as usize).copied())
                .unwrap_or(rig::IDENTITY);

            let (col_obj, col_name) = ctx.add_object("hclCollidable");
            add_string(col_obj, "name", &name);
            add_direct(
                col_obj,
                "transform",
                HkxValue::F32List(rig::to_havok(&bind)),
            );
            add_pointer(col_obj, "shape", shape_name);
            add_direct(
                col_obj,
                "pinchDetectionEnabled",
                HkxValue::Bool(pinch_enabled),
            );
            add_direct(
                col_obj,
                "pinchDetectionPriority",
                HkxValue::I8(pinch_priority as i8),
            );
            add_direct(col_obj, "pinchDetectionRadius", HkxValue::F32(pinch_radius));

            ctx.sim_cloth_data[ci].collidable_names.push(col_name);
            ctx.sim_cloth_data[ci].collidable_transform_indices.push(ti);
        }
    }
}

/// Members: m_start, m_end, m_dir, m_radius, m_capLenSqrdInv.
fn emit_capsule_shape(
    ctx: &mut BakeContext,
    shape: &super::setup::collidable_setup::CapsuleShapeSetup,
) -> String {
    let (shape_obj, shape_name) = ctx.add_object("hclCapsuleShape");
    shape_obj.members.extend(capsule_shape_members(shape.start, shape.end, shape.big_radius));
    shape_name
}

pub fn capsule_shape_members(start: [f32; 4], end: [f32; 4], radius: f32) -> Vec<HkxMember> {
    let mut obj = HkxObject { name: None, offset: 0, signature: 0, class_name: String::new(), members: Vec::new() };
    let shape_obj = &mut obj;
    let dir = capsule_dir(start, end);
    add_direct(shape_obj, "start", HkxValue::F32List(start.to_vec()));
    add_direct(shape_obj, "end", HkxValue::F32List(end.to_vec()));
    add_direct(shape_obj, "dir", HkxValue::F32List(dir.to_vec()));
    add_direct(shape_obj, "radius", HkxValue::F32(radius));
    let len_sqrd = {
        let dx = end[0] - start[0];
        let dy = end[1] - start[1];
        let dz = end[2] - start[2];
        dx * dx + dy * dy + dz * dz
    };
    let cap_len_sqrd_inv = if len_sqrd > 1e-8 { 1.0 / len_sqrd } else { 0.0 };
    add_direct(shape_obj, "capLenSqrdInv", HkxValue::F32(cap_len_sqrd_inv));
    obj.members
}

/// The four authored inputs (small/big sphere centres and radii) drive every other field via the
/// runtime geometry of the double cone connecting the two spheres.
fn emit_tapered_capsule_shape(
    ctx: &mut BakeContext,
    tc: &super::setup::collidable_setup::TaperedCapsuleShapeSetup,
) -> String {
    let (shape_obj, shape_name) = ctx.add_object("hclTaperedCapsuleShape");
    shape_obj.members.extend(tapered_capsule_shape_members(tc.small, tc.big, tc.small_radius, tc.big_radius));
    shape_name
}

pub fn tapered_capsule_shape_members(small: [f32; 4], big: [f32; 4], r_small: f32, r_big: f32) -> Vec<HkxMember> {
    let mut obj = HkxObject { name: None, offset: 0, signature: 0, class_name: String::new(), members: Vec::new() };
    let shape_obj = &mut obj;

    let axis_raw = [big[0] - small[0], big[1] - small[1], big[2] - small[2]];
    let axis_len =
        (axis_raw[0] * axis_raw[0] + axis_raw[1] * axis_raw[1] + axis_raw[2] * axis_raw[2]).sqrt();
    let axis = if axis_len > 1e-10 {
        [
            axis_raw[0] / axis_len,
            axis_raw[1] / axis_len,
            axis_raw[2] / axis_len,
        ]
    } else {
        [0.0, 1.0, 0.0]
    };

    // The cone tangent connects the surfaces of the two spheres; theta is the cone half-angle with
    // sin(theta) = (r_big - r_small) / l, where l is the centre distance.
    let l = axis_len;
    let dr = r_big - r_small;
    let sin_theta = if l > 1e-10 {
        (dr / l).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let cos_theta = (1.0 - sin_theta * sin_theta).sqrt();
    let tan_theta = if cos_theta.abs() > 1e-10 {
        sin_theta / cos_theta
    } else {
        0.0
    };
    let tan_theta_sqr = tan_theta * tan_theta;

    // The apex sits on the small side along the axis, the small-sphere centre pulled back by
    // r_small / sin_theta when the radii differ. Degenerate when the radii are equal (apex at infinity);
    // the runtime only consults coneApex when sin_theta > 0.
    let apex_offset = if sin_theta.abs() > 1e-10 {
        r_small / sin_theta
    } else {
        0.0
    };
    let cone_apex = [
        small[0] - axis[0] * apex_offset,
        small[1] - axis[1] * apex_offset,
        small[2] - axis[2] * apex_offset,
        0.0,
    ];
    let cone_axis = [axis[0], axis[1], axis[2], 0.0];

    // Vanilla FO4 (412 cloth NIFs): d is the small centre's distance to the apex, and lVec, dVec
    // and tanThetaVecNeg are l, d and -tanTheta splatted into all four lanes.
    let d = apex_offset;
    let l_vec = [l; 4];
    let d_vec = [d; 4];
    let tan_theta_vec_neg = [-tan_theta; 4];

    add_direct(shape_obj, "small", HkxValue::F32List(small.to_vec()));
    add_direct(shape_obj, "big", HkxValue::F32List(big.to_vec()));
    add_direct(shape_obj, "coneApex", HkxValue::F32List(cone_apex.to_vec()));
    add_direct(shape_obj, "coneAxis", HkxValue::F32List(cone_axis.to_vec()));
    add_direct(shape_obj, "lVec", HkxValue::F32List(l_vec.to_vec()));
    add_direct(shape_obj, "dVec", HkxValue::F32List(d_vec.to_vec()));
    add_direct(
        shape_obj,
        "tanThetaVecNeg",
        HkxValue::F32List(tan_theta_vec_neg.to_vec()),
    );
    add_direct(shape_obj, "smallRadius", HkxValue::F32(r_small));
    add_direct(shape_obj, "bigRadius", HkxValue::F32(r_big));
    add_direct(shape_obj, "l", HkxValue::F32(l));
    add_direct(shape_obj, "d", HkxValue::F32(d));
    add_direct(shape_obj, "cosTheta", HkxValue::F32(cos_theta));
    add_direct(shape_obj, "sinTheta", HkxValue::F32(sin_theta));
    add_direct(shape_obj, "tanTheta", HkxValue::F32(tan_theta));
    add_direct(shape_obj, "tanThetaSqr", HkxValue::F32(tan_theta_sqr));
    obj.members
}

fn capsule_dir(start: [f32; 4], end: [f32; 4]) -> [f32; 4] {
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];
    let dz = end[2] - start[2];
    let len = (dx * dx + dy * dy + dz * dz).sqrt();
    if len > 1e-10 {
        [dx / len, dy / len, dz / len, 0.0]
    } else {
        [0.0, 1.0, 0.0, 0.0]
    }
}

/// Looks the name up in `transform_set.bone_names` for an exact match, then falls back to the
/// `"bone_N"` synthetic pattern the reverse path emits when the real bone name was unavailable.
fn resolve_bone_index(
    bone_name: &str,
    transform_set: Option<&super::setup::buffer_setup::TransformSetSetupObject>,
) -> u32 {
    if let Some(ts) = transform_set {
        if let Some(idx) = ts.bone_names.iter().position(|n| n == bone_name) {
            return idx as u32;
        }
    }
    if let Some(suffix) = bone_name.strip_prefix("bone_") {
        suffix.parse::<u32>().unwrap_or(0)
    } else {
        0
    }
}

fn phase5_buffers(ctx: &mut BakeContext) {
    let n_buffers = ctx.setup.buffer_setups.len();
    for bi in 0..n_buffers {
        let buf_setup = &ctx.setup.buffer_setups[bi];
        // Vanilla FO4 keeps the simulation buffer in an hclScratchBufferDefinition of type 6
        // (all 451 sim buffers of the 412 vanilla cloth NIFs); display buffers are hclBufferDefinition.
        let (class_name, type_val): (&str, u32) = match buf_setup.buffer_type {
            0 => ("hclBufferDefinition", 1),        // Display
            1 => ("hclBufferDefinition", 2),        // StaticDisplay
            2 => ("hclScratchBufferDefinition", 6), // SimCloth
            3 => ("hclScratchBufferDefinition", 0), // Scratch
            _ => ("hclBufferDefinition", 1),
        };
        let scratch = class_name == "hclScratchBufferDefinition";

        let (num_verts, num_tris) = if let Some(setup_mesh) = &buf_setup.setup_mesh {
            (
                setup_mesh.positions.len() as u32,
                setup_mesh.triangles.len() as u32,
            )
        } else {
            let mut verts = 0u32;
            let mut tris = 0u32;
            for scd in &ctx.sim_cloth_data {
                if let Some(m) = scd.sim_mesh {
                    verts = verts.max(m.positions.len() as u32);
                    tris = tris.max(m.triangles.len() as u32);
                }
            }
            (verts, tris)
        };

        // Vanilla scratch buffers never carry triangles.
        let num_tris = if buf_setup.has_triangles && !scratch {
            num_tris
        } else {
            0
        };
        let has_normals = buf_setup.has_normals;
        let has_tangents = buf_setup.has_tangents;
        let name = buf_setup.name.clone();

        let (buf_obj, buf_name) = ctx.add_object(class_name);
        add_string(buf_obj, "name", &name);
        add_direct(buf_obj, "type", HkxValue::I32(type_val as i32));
        add_direct(buf_obj, "subType", HkxValue::I32(0));
        add_direct(buf_obj, "numVertices", HkxValue::U32(num_verts));
        add_direct(buf_obj, "numTriangles", HkxValue::U32(num_tris));
        add_direct(
            buf_obj,
            "bufferLayout",
            buffer_layout(scratch, has_tangents),
        );
        if scratch {
            add_scalar_array(buf_obj, "triangleIndices", vec![]);
            add_direct(buf_obj, "storeNormals", HkxValue::Bool(has_normals));
            add_direct(
                buf_obj,
                "storeTangentsAndBiTangents",
                HkxValue::Bool(has_tangents),
            );
        }

        ctx.buffer_object_names.push(buf_name);
        ctx.buffer_num_vertices.push(num_verts);
    }
}

/// `hclBufferLayout` as vanilla FO4 writes it. All 904 buffer definitions in the 412 vanilla
/// cloth NIFs use exactly one layout: position and normal as VC_FLOAT4 (0), 16 bytes, each in
/// its own 16-byte-aligned (flags 1) slot of stride 16, tangent/bitangent VC_NONE (250),
/// numSlots 2; triangleFormat is 1 (TF_THREE_INT16) on `hclBufferDefinition` and 2 (TF_OTHER)
/// on `hclScratchBufferDefinition`.
/// shortcut: vanilla never stores tangents, so with `has_tangents` they follow the same
/// one-slot-per-element pattern in slots 2 and 3; verify against a tangent-storing cloth if one appears.
fn buffer_layout(scratch: bool, has_tangents: bool) -> HkxValue {
    const VC_FLOAT4: u8 = 0;
    const VC_NONE: u8 = 250;
    const SF_16BYTE_ALIGNED_START: u8 = 1;
    let used = if has_tangents { 4 } else { 2 };
    let field = |name: &str, v: u8| HkxMember {
        name: name.to_string(),
        value: HkxValue::U8(v),
    };
    let element = |slot: u8| {
        let (conversion, size, slot_id) = if slot < used {
            (VC_FLOAT4, 16, slot)
        } else {
            (VC_NONE, 0, 0)
        };
        HkxValue::Object(vec![
            field("vectorConversion", conversion),
            field("vectorSize", size),
            field("slotId", slot_id),
            field("slotStart", 0),
        ])
    };
    let slot = |slot: u8| {
        let (flags, stride) = if slot < used {
            (SF_16BYTE_ALIGNED_START, 16)
        } else {
            (0, 0)
        };
        HkxValue::Object(vec![field("flags", flags), field("stride", stride)])
    };
    HkxValue::Object(vec![
        HkxMember {
            name: "elementsLayout".to_string(),
            value: HkxValue::Array((0..4).map(element).collect()),
        },
        HkxMember {
            name: "slots".to_string(),
            value: HkxValue::Array((0..4).map(slot).collect()),
        },
        field("numSlots", used),
        field("triangleFormat", if scratch { 2 } else { 1 }),
    ])
}

/// Bind transform of each transform-set bone, when the transform set carries a skeleton.
fn transform_set_binds(ts: Option<&TransformSetSetupObject>) -> Option<Vec<rig::Mat4>> {
    let ts = ts?;
    (!ts.bind_world.is_empty() && ts.bind_world.len() == ts.bone_names.len())
        .then(|| ts.bind_world.iter().map(rig::from_havok).collect())
}

fn member(name: &str, value: HkxValue) -> HkxMember {
    HkxMember {
        name: name.to_string(),
        value,
    }
}

/// Up to four influences as 8-bit weights summing to 255, heaviest first.
fn quantize_weights(mut weights: Vec<(usize, f32)>) -> Vec<(usize, u8)> {
    weights.retain(|w| w.1 > 0.0);
    weights.sort_by(|a, b| b.1.total_cmp(&a.1));
    weights.truncate(4);
    let total: f32 = weights.iter().map(|w| w.1).sum();
    if weights.is_empty() || total <= 0.0 {
        return Vec::new();
    }
    let mut q: Vec<(usize, i32)> = weights
        .iter()
        .map(|&(b, w)| (b, (w / total * 255.0).round() as i32))
        .collect();
    let rounding = 255 - q.iter().map(|w| w.1).sum::<i32>();
    q[0].1 += rounding;
    q.into_iter()
        .filter(|w| w.1 > 0)
        .map(|(b, w)| (b, w as u8))
        .collect()
}

fn vertex_normals(positions: &[[f32; 4]], triangles: &[[u32; 3]]) -> Vec<[f64; 3]> {
    let mut normals = vec![[0.0f64; 3]; positions.len()];
    for t in triangles {
        let p = |i: u32| positions[i as usize].map(f64::from);
        let (a, b, c) = (p(t[0]), p(t[1]), p(t[2]));
        let (u, v) = (
            [b[0] - a[0], b[1] - a[1], b[2] - a[2]],
            [c[0] - a[0], c[1] - a[1], c[2] - a[2]],
        );
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        for &i in t {
            (0..3).for_each(|k| normals[i as usize][k] += n[k]);
        }
    }
    normals
        .into_iter()
        .map(|n| {
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            if len > 1e-12 {
                n.map(|v| v / len)
            } else {
                [0.0, 0.0, 1.0]
            }
        })
        .collect()
}

/// Members of an FO4 `hclObjectSpaceSkinPNOperator` for the sim cloth's source mesh, laid out like
/// vanilla: `transformSubset` lists the used bones, `boneFromSkinMeshTransforms` their inverse binds,
/// and the `hclObjectSpaceDeformer` holds 16-vertex blocks per influence count (4, 3, 2, 1; a
/// `controlBytes` entry each, the last vertex repeated to fill a block) with packed mesh-space
/// positions and normals in `localPNs`. Returns the members, the used bones and the bone carrying the
/// most weight.
fn object_space_skin(
    ctx: &BakeContext,
    ts_idx: usize,
) -> (Vec<HkxMember>, Vec<usize>, Option<usize>) {
    let ts = ctx.setup.transform_set_setups.get(ts_idx);
    let binds = transform_set_binds(ts);
    let mesh = ctx
        .sim_cloth_data
        .iter()
        .find_map(|scd| scd.sim_mesh.and_then(|sm| sm.source_mesh.as_deref()));
    let (positions, triangles, normals_in, bone_names, bone_weights) = match mesh {
        Some(m) => (
            &m.positions,
            &m.triangles,
            &m.normals,
            &m.bone_names,
            &m.bone_weights,
        ),
        None => return (Vec::new(), Vec::new(), None),
    };
    let ts_bone = |source_bone: usize| -> Option<usize> {
        match ts {
            Some(ts) if !ts.bone_names.is_empty() => {
                let name = bone_names.get(source_bone)?;
                ts.bone_names.iter().position(|b| b == name)
            }
            _ => Some(source_bone),
        }
    };
    let n = positions.len();
    let mut influences: Vec<Vec<(usize, u8)>> = (0..n)
        .map(|v| {
            let raw = bone_weights.get(v).map_or(&[][..], Vec::as_slice);
            quantize_weights(
                raw.iter()
                    .filter_map(|p| Some((ts_bone(p[0] as usize)?, p[1])))
                    .collect(),
            )
        })
        .collect();
    for vw in influences.iter_mut().filter(|vw| vw.is_empty()) {
        vw.push((0, 255));
    }
    let mut subset: Vec<usize> = influences.iter().flatten().map(|w| w.0).collect();
    subset.sort_unstable();
    subset.dedup();
    let local_index = |bone: usize| subset.binary_search(&bone).unwrap() as u16;
    let mut weight_sum = vec![0u32; subset.len()];
    for &(b, w) in influences.iter().flatten() {
        weight_sum[local_index(b) as usize] += u32::from(w);
    }
    let heaviest = (0..subset.len())
        .max_by_key(|&i| weight_sum[i])
        .map(|i| subset[i]);

    let normals: Vec<[f64; 3]> = if normals_in.len() == n {
        normals_in
            .iter()
            .map(|v| [v[0], v[1], v[2]].map(f64::from))
            .collect()
    } else {
        vertex_normals(positions, triangles)
    };
    let packed = |v: [f64; 3]| rig::pack_vector(v).into_iter().map(HkxValue::I16);

    const BLEND_ENTRIES: [&str; 4] = [
        "fourBlendEntries",
        "threeBlendEntries",
        "twoBlendEntries",
        "oneBlendEntries",
    ];
    let mut entries: [Vec<HkxValue>; 4] = Default::default();
    let mut control_bytes = Vec::new();
    let mut local_pns = Vec::new();
    for kind in 0..4usize {
        let count = 4 - kind;
        let verts: Vec<usize> = (0..n).filter(|&v| influences[v].len() == count).collect();
        for chunk in verts.chunks(16) {
            let lanes: Vec<usize> = (0..16).map(|i| chunk[i.min(chunk.len() - 1)]).collect();
            let mut fields = vec![member(
                "vertexIndices",
                HkxValue::Array(lanes.iter().map(|&v| HkxValue::U16(v as u16)).collect()),
            )];
            fields.push(member(
                "boneIndices",
                HkxValue::Array(
                    lanes
                        .iter()
                        .flat_map(|&v| {
                            influences[v]
                                .iter()
                                .map(|w| HkxValue::U16(local_index(w.0)))
                        })
                        .collect(),
                ),
            ));
            if count > 1 {
                fields.push(member(
                    "boneWeights",
                    HkxValue::Array(
                        lanes
                            .iter()
                            .flat_map(|&v| influences[v].iter().map(|w| HkxValue::U8(w.1)))
                            .collect(),
                    ),
                ));
            }
            entries[kind].push(HkxValue::Object(fields));
            control_bytes.push(HkxValue::U8(kind as u8));
            let position =
                |v: usize| [positions[v][0], positions[v][1], positions[v][2]].map(f64::from);
            local_pns.push(HkxValue::Object(vec![
                member(
                    "localPosition",
                    HkxValue::Array(lanes.iter().flat_map(|&v| packed(position(v))).collect()),
                ),
                member(
                    "localNormal",
                    HkxValue::Array(lanes.iter().flat_map(|&v| packed(normals[v])).collect()),
                ),
            ]));
        }
    }
    let mut deformer: Vec<HkxMember> = BLEND_ENTRIES
        .iter()
        .zip(entries)
        .map(|(name, e)| member(name, HkxValue::Array(e)))
        .collect();
    deformer.extend([
        member("controlBytes", HkxValue::Array(control_bytes)),
        member("startVertexIndex", HkxValue::U16(0)),
        member("endVertexIndex", HkxValue::U16(n.saturating_sub(1) as u16)),
        member("batchSizeSpu", HkxValue::U16(512)),
        member("partialWrite", HkxValue::Bool(false)),
    ]);
    let bone_from_skin: Vec<HkxValue> = subset
        .iter()
        .map(|&b| {
            let inverse = binds
                .as_ref()
                .and_then(|w| w.get(b))
                .and_then(rig::invert_affine)
                .unwrap_or(rig::IDENTITY);
            HkxValue::F32List(rig::to_havok(&inverse))
        })
        .collect();
    let members = vec![
        member(
            "boneFromSkinMeshTransforms",
            HkxValue::Array(bone_from_skin),
        ),
        member(
            "transformSubset",
            HkxValue::Array(subset.iter().map(|&b| HkxValue::U16(b as u16)).collect()),
        ),
        member("objectSpaceDeformer", HkxValue::Object(deformer)),
        member("localPNs", HkxValue::Array(local_pns)),
        member("localUnpackedPNs", HkxValue::Array(vec![])),
    ];
    (members, subset, heaviest)
}

fn phase6_operators(ctx: &mut BakeContext) {
    let n_ops = ctx.setup.operator_setups.len();
    for oi in 0..n_ops {
        let op_name = emit_operator(ctx, oi);
        if let Some(name) = op_name {
            ctx.operator_object_names.push(name);
        }
    }
}

/// What an operator reads and writes, for the usage records of the states that run it.
#[derive(Default, Clone)]
struct OperatorAccess {
    /// (buffer, component mask: bit 0 position, bit 1 normal)
    buffer_reads: Vec<(usize, u8)>,
    buffer_writes: Vec<(usize, u8)>,
    triangles_read: Vec<usize>,
    /// (transform set, bones)
    transform_reads: Vec<(usize, Vec<usize>)>,
    transform_writes: Vec<(usize, Vec<usize>)>,
}

const POSITION: u8 = 1;
const NORMAL: u8 = 2;

fn emit_operator(ctx: &mut BakeContext, oi: usize) -> Option<String> {
    let setup = ctx.setup;
    let op = &setup.operator_setups[oi];
    let buffer_idx = |name: &str| ctx.buffer_name_to_idx.get(name).copied().unwrap_or(0);
    let ts_idx = |name: &str| {
        ctx.transform_set_name_to_idx
            .get(name)
            .copied()
            .unwrap_or(0)
    };
    let sc_idx = |name: &str| ctx.sim_cloth_name_to_idx.get(name).copied().unwrap_or(0);
    let mut access = OperatorAccess::default();
    let (class_name, members): (String, Vec<HkxMember>) = match op {
        OperatorSetupObject::Simulate(s) => {
            let sc = sc_idx(&s.sim_cloth_setup_name);
            let (sub_steps, n_iter, adapt, explicit_order) = match s.configs.first() {
                Some(cfg) => (
                    cfg.num_substeps as u32,
                    cfg.num_solve_iterations as i32,
                    cfg.adapt_constraint_stiffness,
                    cfg.constraint_execution_order_names.clone(),
                ),
                None => (1, 3, false, vec![]),
            };
            let exec: Vec<HkxValue> = if explicit_order.is_empty() {
                vanilla_constraint_order(ctx, sc)
            } else {
                explicit_order
                    .iter()
                    .map(|name_or_idx| HkxValue::I32(name_or_idx.parse::<i32>().unwrap_or(0)))
                    .collect()
            };
            (
                "hclSimulateOperator".into(),
                vec![
                    member("simClothIndex", HkxValue::U32(sc as u32)),
                    member("subSteps", HkxValue::U32(sub_steps)),
                    member("numberOfSolveIterations", HkxValue::I32(n_iter)),
                    member("constraintExecution", HkxValue::Array(exec)),
                    member("adaptConstraintStiffness", HkxValue::Bool(adapt)),
                ],
            )
        }

        OperatorSetupObject::Skin(s) => {
            let ts = ts_idx(&s.transform_set_name);
            let out = buffer_idx(&s.output_buffer_name);
            let (mut members, subset, heaviest) = object_space_skin(ctx, ts);
            if ctx.transfer_motion_bone.is_none() {
                ctx.transfer_motion_bone = heaviest;
            }
            access.buffer_writes.push((
                out,
                if s.skin_normals {
                    POSITION | NORMAL
                } else {
                    POSITION
                },
            ));
            access.transform_reads.push((ts, subset));
            members.push(member("transformSetIndex", HkxValue::U32(ts as u32)));
            members.push(member("outputBufferIndex", HkxValue::U32(out as u32)));
            ("hclObjectSpaceSkinPNOperator".into(), members)
        }

        OperatorSetupObject::MeshBoneDeform(s) => {
            let input = buffer_idx(&s.input_buffer_name);
            let out_ts = ts_idx(&s.output_transform_set_name);
            let (pairs, local_transforms, bones) = compute_triangle_bone_binding(ctx, s);
            access.buffer_reads.push((input, POSITION));
            access.triangles_read.push(input);
            access.transform_writes.push((out_ts, bones));
            (
                "hclSimpleMeshBoneDeformOperator".into(),
                vec![
                    member("inputBufferIdx", HkxValue::U32(input as u32)),
                    member("outputTransformSetIdx", HkxValue::U32(out_ts as u32)),
                    member("triangleBonePairs", HkxValue::Array(pairs)),
                    member("localBoneTransforms", HkxValue::Array(local_transforms)),
                ],
            )
        }

        OperatorSetupObject::CopyVertices(s) => {
            let (input, output) = (
                buffer_idx(&s.input_buffer_name),
                buffer_idx(&s.output_buffer_name),
            );
            let mask = if s.copy_normals {
                POSITION | NORMAL
            } else {
                POSITION
            };
            access.buffer_reads.push((input, mask));
            access.buffer_writes.push((output, mask));
            let count = ctx.buffer_num_vertices.get(input).copied().unwrap_or(0);
            (
                "hclCopyVerticesOperator".into(),
                vec![
                    member("inputBufferIdx", HkxValue::U32(input as u32)),
                    member("outputBufferIdx", HkxValue::U32(output as u32)),
                    member("numberOfVertices", HkxValue::U32(count)),
                    member("startVertexIn", HkxValue::U32(0)),
                    member("startVertexOut", HkxValue::U32(0)),
                    member("copyNormals", HkxValue::Bool(s.copy_normals)),
                ],
            )
        }

        OperatorSetupObject::MoveParticles(s) => {
            let sc = sc_idx(&s.sim_cloth_setup_name);
            let reference = buffer_idx(&s.display_buffer_name);
            access.buffer_reads.push((reference, POSITION));
            let pairs: Vec<HkxValue> = ctx.sim_cloth_data.get(sc).map_or(vec![], |scd| {
                scd.fixed_indices
                    .iter()
                    .map(|&p| {
                        let vertex = scd
                            .sim_mesh
                            .and_then(|m| m.sim_to_render_map.get(p as usize))
                            .and_then(|v| v.first().copied())
                            .map_or(p, |v| v as u16);
                        HkxValue::Object(vec![
                            member("vertexIndex", HkxValue::U16(vertex)),
                            member("particleIndex", HkxValue::U16(p)),
                        ])
                    })
                    .collect()
            });
            (
                "hclMoveParticlesOperator".into(),
                vec![
                    member("vertexParticlePairs", HkxValue::Array(pairs)),
                    member("simClothIndex", HkxValue::U32(sc as u32)),
                    member("refBufferIdx", HkxValue::U32(reference as u32)),
                ],
            )
        }

        OperatorSetupObject::GatherAllVertices(s) => {
            let (input, output) = (
                buffer_idx(&s.input_buffer_name),
                buffer_idx(&s.output_buffer_name),
            );
            let mask = if s.gather_normals {
                POSITION | NORMAL
            } else {
                POSITION
            };
            access.buffer_reads.push((input, mask));
            access.buffer_writes.push((output, mask));
            let indices = s.vertex_input_from_vertex_output.clone();
            let derived_partial = s.partial_gather || indices.iter().any(|&v| v < 0);
            (
                "hclGatherAllVerticesOperator".into(),
                vec![
                    member(
                        "vertexInputFromVertexOutput",
                        HkxValue::Array(indices.into_iter().map(HkxValue::I16).collect()),
                    ),
                    member("inputBufferIdx", HkxValue::U32(input as u32)),
                    member("outputBufferIdx", HkxValue::U32(output as u32)),
                    member("gatherNormals", HkxValue::Bool(s.gather_normals)),
                    member("partialGather", HkxValue::Bool(derived_partial)),
                ],
            )
        }

        OperatorSetupObject::Opaque(s) => (s.class_name.clone(), s.members.clone()),
    };
    let op_name = op.name().to_string();
    let opaque = matches!(op, OperatorSetupObject::Opaque(_));
    let (op_obj, name) = ctx.add_object(&class_name);
    if !opaque {
        add_string(op_obj, "name", &op_name);
    }
    op_obj.members.extend(members);
    ctx.operator_access.push(access);
    Some(name)
}

/// Vanilla FO4 runs local range sets first, then the other sets in order, then the stretch links,
/// then -1 (e.g. `[0, 2, 1, -1]` for standard, stretch, bend; `[1, 0, 3, 2, -1]` with a local range).
fn vanilla_constraint_order(ctx: &BakeContext, sc: usize) -> Vec<HkxValue> {
    let Some(scd) = ctx.sim_cloth_data.get(sc) else {
        return vec![];
    };
    let class = |name: &String| {
        ctx.name_to_index
            .get(name)
            .map_or("", |&i| ctx.objects[i].class_name.as_str())
    };
    let sets = &scd.batched_constraint_names;
    let rank = |i: usize| match class(&sets[i]) {
        "hclLocalRangeConstraintSet" => 0,
        "hclStretchLinkConstraintSet" => 2,
        _ => 1,
    };
    let mut order: Vec<usize> = (0..sets.len()).collect();
    order.sort_by_key(|&i| rank(i));
    order
        .into_iter()
        .map(|i| HkxValue::I32(i as i32))
        .chain([HkxValue::I32(-1)])
        .collect()
}

/// `triangleBonePairs` / `localBoneTransforms` for the driven bones (`deformed_bones`, or every bone
/// of the transform set): each bone rides the sim triangle whose centroid is nearest its bind
/// origin, with `bone = triangleFrame * local` (`rig::triangle_frame`). Offsets are byte offsets:
/// 64 per bone matrix, 6 per 16-bit index triangle. Returns the driven bone indices too.
fn compute_triangle_bone_binding(
    ctx: &BakeContext,
    op_setup: &MeshBoneDeformSetup,
) -> (Vec<HkxValue>, Vec<HkxValue>, Vec<usize>) {
    let ts_idx = ctx
        .transform_set_name_to_idx
        .get(&op_setup.output_transform_set_name)
        .copied()
        .unwrap_or(0);
    let Some(tset) = ctx.setup.transform_set_setups.get(ts_idx) else {
        return (vec![], vec![], vec![]);
    };
    let Some(sim_mesh) = ctx
        .sim_cloth_data
        .iter()
        .find_map(|scd| scd.sim_mesh.filter(|m| !m.triangles.is_empty()))
    else {
        return (vec![], vec![], vec![]);
    };
    let n_bones = tset.bone_names.len();
    let mut bones: Vec<usize> = if op_setup.deformed_bones.is_empty() {
        (0..n_bones).collect()
    } else {
        op_setup
            .deformed_bones
            .iter()
            .filter_map(|b| tset.bone_names.iter().position(|n| n == b))
            .collect()
    };
    // shortcut: offsets are 16-bit, so bones past 1023 and triangles past 10922 cannot be addressed;
    // split such cloth into several sim cloths if it ever comes up.
    bones.retain(|&b| b < 1024);
    bones.sort_unstable();
    bones.dedup();

    let binds = transform_set_binds(Some(tset));
    let rest = &op_setup.bone_rest_positions;
    let position = |p: [f32; 4]| [p[0], p[1], p[2]].map(f64::from);
    let frames: Vec<(usize, rig::Mat4, [f64; 3])> = sim_mesh
        .triangles
        .iter()
        .take(10923)
        .enumerate()
        .filter_map(|(ti, t)| {
            let [a, b, c] = t.map(|v| position(sim_mesh.positions[v as usize]));
            let frame = rig::triangle_frame(a, b, c);
            rig::invert_affine(&frame)?;
            Some((ti, frame, [frame[0][3], frame[1][3], frame[2][3]]))
        })
        .collect();
    if frames.is_empty() {
        return (vec![], vec![], vec![]);
    }

    let mut pairs = Vec::with_capacity(bones.len());
    let mut local_transforms = Vec::with_capacity(bones.len());
    for (i, &bone) in bones.iter().enumerate() {
        let world: Option<rig::Mat4> = binds.as_ref().map(|w| w[bone]).or_else(|| {
            let r = rest.get(bone).filter(|r| r.len() >= 3)?;
            let mut m = rig::IDENTITY;
            (0..3).for_each(|k| m[k][3] = f64::from(r[k]));
            Some(m)
        });
        let (ti, frame, centroid) = match &world {
            Some(w) => {
                let origin = [w[0][3], w[1][3], w[2][3]];
                let dist = |c: &[f64; 3]| (0..3).map(|k| (c[k] - origin[k]).powi(2)).sum::<f64>();
                *frames
                    .iter()
                    .min_by(|a, b| dist(&a.2).total_cmp(&dist(&b.2)))
                    .unwrap()
            }
            None => frames[i * frames.len() / bones.len()],
        };
        let world = world.unwrap_or_else(|| {
            let mut m = rig::IDENTITY;
            (0..3).for_each(|k| m[k][3] = centroid[k]);
            m
        });
        let local = rig::mul(&rig::invert_affine(&frame).unwrap(), &world);
        pairs.push(HkxValue::Object(vec![
            member("boneOffset", HkxValue::U16((bone * 64) as u16)),
            member("triangleOffset", HkxValue::U16((ti * 6) as u16)),
        ]));
        local_transforms.push(HkxValue::F32List(rig::to_havok(&local)));
    }
    (pairs, local_transforms, bones)
}

// hclBufferUsage component flags.
const USAGE_READ: u8 = 1;
const USAGE_WRITE: u8 = 2;
const USAGE_FULL_WRITE: u8 = 4;
const USAGE_READ_BEFORE_WRITE: u8 = 8;

/// `hclClothState` with the buffer and transform usage of its operators, as vanilla records it:
/// per buffer component READ (+ READ_BEFORE_WRITE when nothing in the state wrote it first) and
/// WRITE | FULL_WRITE; per transform set the read / read-before-write / written bone bitsets.
fn phase7_states(ctx: &mut BakeContext) {
    let setup = ctx.setup;
    let n_sim_cloths = setup.sim_cloth_setups.len();
    for state_json in &setup.state_setups {
        let name = state_json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let op_indices: Vec<u32> = state_json
            .get("operator_indices")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u32))
                    .collect()
            })
            .unwrap_or_default();

        let mut buffers: std::collections::BTreeMap<usize, ([u8; 4], bool, [bool; 4])> =
            Default::default();
        let mut tsets: std::collections::BTreeMap<usize, [std::collections::BTreeSet<usize>; 3]> =
            Default::default();
        let components = |mask: u8| (0..2).filter(move |c| mask & (1 << c) != 0);
        for &oi in &op_indices {
            let Some(access) = ctx.operator_access.get(oi as usize) else {
                continue;
            };
            for &(b, mask) in &access.buffer_reads {
                let (flags, _, written) = buffers.entry(b).or_default();
                for c in components(mask) {
                    flags[c] |= USAGE_READ
                        | if written[c] {
                            0
                        } else {
                            USAGE_READ_BEFORE_WRITE
                        };
                }
            }
            for &b in &access.triangles_read {
                buffers.entry(b).or_default().1 = true;
            }
            for &(b, mask) in &access.buffer_writes {
                let (flags, _, written) = buffers.entry(b).or_default();
                for c in components(mask) {
                    flags[c] |= USAGE_WRITE | USAGE_FULL_WRITE;
                    written[c] = true;
                }
            }
            for (ts, bones) in &access.transform_reads {
                let [read, before_write, written] = tsets.entry(*ts).or_default();
                for &b in bones {
                    read.insert(b);
                    if !written.contains(&b) {
                        before_write.insert(b);
                    }
                }
            }
            for (ts, bones) in &access.transform_writes {
                tsets.entry(*ts).or_default()[2].extend(bones.iter().copied());
            }
        }

        let used_buffers: Vec<HkxValue> = buffers
            .into_iter()
            .map(|(b, (flags, triangles, _))| {
                HkxValue::Object(vec![
                    member("bufferIndex", HkxValue::U32(b as u32)),
                    member(
                        "bufferUsage",
                        HkxValue::Object(vec![
                            member(
                                "perComponentFlags",
                                HkxValue::Array(flags.map(HkxValue::U8).to_vec()),
                            ),
                            member("trianglesRead", HkxValue::Bool(triangles)),
                        ]),
                    ),
                    member("shadowBufferIndex", HkxValue::U32(b as u32)),
                ])
            })
            .collect();
        let used_tsets: Vec<HkxValue> = tsets
            .into_iter()
            .map(|(ts, [read, before_write, written])| {
                let num_bits = ctx
                    .setup
                    .transform_set_setups
                    .get(ts)
                    .map_or(0, |t| t.bone_names.len());
                let flags = (if read.is_empty() { 0 } else { USAGE_READ })
                    | (if written.is_empty() { 0 } else { USAGE_WRITE })
                    | (if before_write.is_empty() {
                        0
                    } else {
                        USAGE_READ_BEFORE_WRITE
                    });
                let none = std::collections::BTreeSet::new();
                let tracker = |sets: [&std::collections::BTreeSet<usize>; 3]| {
                    HkxValue::Object(vec![
                        member("read", bitset(sets[0], num_bits)),
                        member("readBeforeWrite", bitset(sets[1], num_bits)),
                        member("written", bitset(sets[2], num_bits)),
                    ])
                };
                HkxValue::Object(vec![
                    member("transformSetIndex", HkxValue::U32(ts as u32)),
                    member(
                        "transformSetUsage",
                        HkxValue::Object(vec![
                            member(
                                "perComponentFlags",
                                HkxValue::Array(vec![HkxValue::U8(flags), HkxValue::U8(0)]),
                            ),
                            member(
                                "perComponentTransformTrackers",
                                HkxValue::Array(vec![
                                    tracker([&read, &before_write, &written]),
                                    tracker([&none, &none, &none]),
                                ]),
                            ),
                        ]),
                    ),
                ])
            })
            .collect();

        let (state_obj, state_name) = ctx.add_object("hclClothState");
        add_string(state_obj, "name", &name);
        add_scalar_array(
            state_obj,
            "operators",
            op_indices.into_iter().map(HkxValue::U32).collect(),
        );
        add_struct_array(state_obj, "usedBuffers", used_buffers);
        add_struct_array(state_obj, "usedTransformSets", used_tsets);
        // Vanilla lists the sim cloth in every state, the Animate one (no simulate operator) included.
        add_scalar_array(
            state_obj,
            "usedSimCloths",
            (0..n_sim_cloths).map(|s| HkxValue::U32(s as u32)).collect(),
        );
        ctx.state_object_names.push(state_name);
    }
}

/// `hkBitField`: `{storage: {words, numBits}}`.
fn bitset(bits: &std::collections::BTreeSet<usize>, num_bits: usize) -> HkxValue {
    let mut words = vec![0u32; num_bits.div_ceil(32)];
    for &b in bits.iter().filter(|&&b| b < num_bits) {
        words[b / 32] |= 1 << (b % 32);
    }
    HkxValue::Object(vec![member(
        "storage",
        HkxValue::Object(vec![
            member(
                "words",
                HkxValue::Array(words.into_iter().map(HkxValue::U32).collect()),
            ),
            member("numBits", HkxValue::I32(num_bits as i32)),
        ]),
    )])
}

fn phase8_transform_sets(ctx: &mut BakeContext) {
    let n_tsets = ctx.setup.transform_set_setups.len();
    for ti in 0..n_tsets {
        let ts = &ctx.setup.transform_set_setups[ti];
        let ts_name = ts.name.clone();
        let n_bones = ts.bone_names.len() as u32;
        let (ts_obj, obj_name) = ctx.add_object("hclTransformSetDefinition");
        add_string(ts_obj, "name", &ts_name);
        // Every vanilla FO4 transform set is type 1.
        add_direct(ts_obj, "type", HkxValue::I32(1));
        add_direct(ts_obj, "numTransforms", HkxValue::U32(n_bones));
        ctx.transform_set_object_names.push(obj_name);
    }
}

fn phase9_finalize(ctx: &mut BakeContext) {
    let n_cloths = ctx.sim_cloth_data.len();

    for ci in 0..n_cloths {
        emit_sim_cloth_data(ctx, ci);
    }

    let cloth_name = ctx.setup.name.clone();
    let buf_names = ctx.buffer_object_names.clone();
    let ts_names = ctx.transform_set_object_names.clone();
    let sc_names: Vec<String> = ctx
        .sim_cloth_data
        .iter()
        .map(|scd| scd.sim_cloth_object_name.clone())
        .collect();
    let state_names = ctx.state_object_names.clone();
    let op_names = ctx.operator_object_names.clone();

    let (cloth_obj, cloth_obj_name) = ctx.add_object("hclClothData");
    add_string(cloth_obj, "name", &cloth_name);
    // `hclClothData::m_targetPlatform` (`hkEnum<Platform, hkUint32>`). Bethesda PC value:
    // HCL_PLATFORM_X64 = 1 << 1 = 2. Without it the runtime treats the field as HCL_PLATFORM_INVALID (0)
    // and can silently disable cloth simulation.
    const HCL_PLATFORM_X64: u32 = 1 << 1;
    add_direct(cloth_obj, "targetPlatform", HkxValue::U32(HCL_PLATFORM_X64));
    add_ptr_array(cloth_obj, "simClothDatas", sc_names);
    add_ptr_array(cloth_obj, "bufferDefinitions", buf_names);
    add_ptr_array(cloth_obj, "transformSetDefinitions", ts_names);
    add_ptr_array(cloth_obj, "operators", op_names);
    add_ptr_array(cloth_obj, "clothStateDatas", state_names);
    add_struct_array(cloth_obj, "stateTransitions", vec![]);
    add_ptr_array(cloth_obj, "actions", vec![]);

    let variant = |name: &str, class: &str, target: String| {
        HkxValue::Object(vec![
            member(
                "name",
                HkxValue::String {
                    value: name.to_string(),
                    is_null: false,
                },
            ),
            member(
                "className",
                HkxValue::String {
                    value: class.to_string(),
                    is_null: false,
                },
            ),
            member("variant", pending_ptr(target)),
        ])
    };
    let mut variants = vec![variant("", "hclClothData", cloth_obj_name)];
    // Vanilla blobs end with the skeleton whose bone names bind the transform set to the game skeleton.
    if let Some(skeleton_name) = emit_skeleton(ctx) {
        variants.push(variant("", "hkaSkeleton", skeleton_name));
    }

    let (root_obj, _) = ctx.add_object("hkRootLevelContainer");
    add_struct_array(root_obj, "namedVariants", variants);
}

/// `hkaSkeleton` from the first transform set that carries bind transforms: same bones in the same
/// order (so its bone count equals `numTransforms`), parent-relative reference pose.
fn emit_skeleton(ctx: &mut BakeContext) -> Option<String> {
    let ts = ctx
        .setup
        .transform_set_setups
        .iter()
        .find(|ts| transform_set_binds(Some(ts)).is_some())?;
    let worlds = transform_set_binds(Some(ts))?;
    let parent = |i: usize| {
        ts.parent_indices
            .get(i)
            .copied()
            .filter(|&p| p >= 0 && (p as usize) < i)
    };
    let pose: Vec<HkxValue> = (0..worlds.len())
        .map(|i| {
            let local = match parent(i) {
                Some(p) => rig::mul(
                    &rig::invert_affine(&worlds[p as usize]).unwrap_or(rig::IDENTITY),
                    &worlds[i],
                ),
                None => worlds[i],
            };
            HkxValue::F32List(rig::qs_transform(&local).to_vec())
        })
        .collect();
    let bones: Vec<HkxValue> = ts
        .bone_names
        .iter()
        .map(|n| {
            HkxValue::Object(vec![
                member(
                    "name",
                    HkxValue::String {
                        value: n.clone(),
                        is_null: false,
                    },
                ),
                member("lockTranslation", HkxValue::Bool(false)),
            ])
        })
        .collect();
    let parents: Vec<HkxValue> = (0..worlds.len())
        .map(|i| HkxValue::I16(parent(i).map_or(-1, |p| p as i16)))
        .collect();
    let name = if ts.skeleton_name.is_empty() {
        "Root".to_string()
    } else {
        ts.skeleton_name.clone()
    };
    let (obj, obj_name) = ctx.add_object("hkaSkeleton");
    add_string(obj, "name", &name);
    add_scalar_array(obj, "parentIndices", parents);
    add_struct_array(obj, "bones", bones);
    add_struct_array(obj, "referencePose", pose);
    for empty in ["referenceFloats", "floatSlots", "localFrames", "partitions"] {
        add_struct_array(obj, empty, vec![]);
    }
    Some(obj_name)
}

/// `hclSimClothData::m_triangleFlips`: one bit per triangle, most significant bit first, set when
/// the triangle's face normal opposes its vertex normals.
fn triangle_flips(mesh: Option<&SimulationSetupMesh>) -> Vec<u8> {
    let Some(mesh) = mesh else { return Vec::new() };
    let mut bytes = vec![0u8; mesh.triangles.len().div_ceil(8)];
    if mesh.normals.len() != mesh.positions.len() {
        return bytes;
    }
    for (t, tri) in mesh.triangles.iter().enumerate() {
        let [p, q, r] = tri.map(|v| mesh.positions[v as usize].map(f64::from));
        let (u, v) = ([q[0] - p[0], q[1] - p[1], q[2] - p[2]], [r[0] - p[0], r[1] - p[1], r[2] - p[2]]);
        let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
        let vote: f64 = tri.iter().map(|&i| { let m = mesh.normals[i as usize].map(f64::from); n[0] * m[0] + n[1] * m[1] + n[2] * m[2] }).sum();
        if vote < 0.0 {
            bytes[t / 8] |= 1 << (7 - t % 8);
        }
    }
    bytes
}

fn emit_sim_cloth_data(ctx: &mut BakeContext, ci: usize) {
    let transfer_bone = ctx.transfer_motion_bone.unwrap_or(0) as u32;
    let scd = &ctx.sim_cloth_data[ci];
    let setup = scd.setup;
    let sc_name = setup.name.clone();
    let gravity = setup.gravity;
    let particle_values = scd.particle_member_values.clone();
    let fixed_indices = scd.fixed_indices.clone();
    let field_f32 = |pv: &HkxValue, name: &str| match pv {
        HkxValue::Object(members) => members
            .iter()
            .find(|m| m.name == name)
            .and_then(|m| {
                if let HkxValue::F32(v) = m.value {
                    Some(v)
                } else {
                    None
                }
            })
            .unwrap_or(0.0),
        _ => 0.0,
    };
    let total_mass = particle_values
        .iter()
        .map(|pv| field_f32(pv, "mass"))
        .sum::<f32>()
        .max(1.0);
    let max_radius = particle_values
        .iter()
        .map(|pv| field_f32(pv, "radius"))
        .fold(0.0f32, f32::max);
    let n_particles = particle_values.len();
    let batched_constraint_names = scd.batched_constraint_names.clone();
    let collidable_names = scd.collidable_names.clone();
    let collidable_transform_indices = scd.collidable_transform_indices.clone();
    let collidable_offsets = setup.collidable_offsets.clone();
    let tri_indices: Vec<u32> = scd
        .sim_mesh
        .map(|m| m.triangles.iter().flat_map(|t| t.iter().copied()).collect())
        .unwrap_or_default();
    let pose_name = scd.pose_object_name.clone();
    let passthrough_members = setup.passthrough_members.clone();
    let pinching: Vec<HkxValue> = setup
        .collidable_setups
        .iter()
        .map(|c| {
            HkxValue::Object(vec![
                member(
                    "pinchDetectionEnabled",
                    HkxValue::Bool(c.pinch_detection_enabled),
                ),
                member(
                    "pinchDetectionPriority",
                    HkxValue::I8(c.pinch_detection_priority as i8),
                ),
                member(
                    "pinchDetectionRadius",
                    HkxValue::F32(c.pinch_detection_radius),
                ),
            ])
        })
        .collect();

    // FO4 (hk_2014.1.0) keeps collisionTolerance, subSteps and the pinch / landscape / transfer
    // switches inside simulationInfo.
    let sim_info = HkxValue::Object(vec![
        // Every vanilla gravity has w = 1.
        member("gravity", HkxValue::F32List(vec![gravity[0], gravity[1], gravity[2], 1.0])),
        member(
            "globalDampingPerSecond",
            HkxValue::F32(setup.global_damping_per_second),
        ),
        member(
            "collisionTolerance",
            HkxValue::F32(setup.collision_tolerance),
        ),
        member("subSteps", HkxValue::U32(0)),
        member(
            "pinchDetectionEnabled",
            HkxValue::Bool(setup.enable_pinch_detection),
        ),
        member("landscapeCollisionEnabled", HkxValue::Bool(false)),
        member(
            "transferMotionEnabled",
            HkxValue::Bool(setup.enable_transfer_motion),
        ),
    ]);

    // m_collidableTransformMap needs three parallel arrays: one transformSetIndex (the set driving every
    // entry), one transformIndex per collidable, and one hkMatrix4 offset per collidable. Offsets are
    // padded with identity if the setup supplied fewer than n_collidables.
    let n_col = collidable_transform_indices.len();
    let identity_4x4 = [
        1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let mut offsets_padded: Vec<[f32; 16]> = collidable_offsets;
    offsets_padded.resize(n_col, identity_4x4);
    let ctm = HkxValue::Object(vec![
        member(
            "transformSetIndex",
            HkxValue::I32(setup.collidable_transform_set_index as i32),
        ),
        member(
            "transformIndices",
            HkxValue::Array(
                collidable_transform_indices
                    .iter()
                    .map(|&i| HkxValue::U32(i))
                    .collect(),
            ),
        ),
        member(
            "offsets",
            HkxValue::Array(
                offsets_padded
                    .iter()
                    .map(|m| HkxValue::F32List(m.to_vec()))
                    .collect(),
            ),
        ),
    ]);
    let collision_mask = if n_col >= 32 {
        u32::MAX
    } else {
        (1u32 << n_col) - 1
    };
    // Vanilla transfer-motion settings (cape "Robes").
    let transfer = HkxValue::Object(vec![
        member("transformSetIndex", HkxValue::U32(0)),
        member("transformIndex", HkxValue::U32(transfer_bone)),
        member("transferTranslationMotion", HkxValue::Bool(true)),
        member("minTranslationSpeed", HkxValue::F32(0.0)),
        member("maxTranslationSpeed", HkxValue::F32(10.0)),
        member("minTranslationBlend", HkxValue::F32(0.7)),
        member("maxTranslationBlend", HkxValue::F32(0.7)),
        member("transferRotationMotion", HkxValue::Bool(true)),
        member("minRotationSpeed", HkxValue::F32(60.0)),
        member("maxRotationSpeed", HkxValue::F32(180.0)),
        member("minRotationBlend", HkxValue::F32(0.0)),
        member("maxRotationBlend", HkxValue::F32(0.5)),
    ]);
    let landscape = HkxValue::Object(vec![
        member("landscapeRadius", HkxValue::F32(0.05)),
        member(
            "enableStuckParticleDetection",
            HkxValue::Bool(setup.enable_stuck_particle_detection),
        ),
        member("stuckParticlesStretchFactorSq", HkxValue::F32(9.0)),
        member("pinchDetectionEnabled", HkxValue::Bool(false)),
        member("pinchDetectionPriority", HkxValue::I8(0)),
        member("pinchDetectionRadius", HkxValue::F32(0.0)),
    ]);
    let num_tris = tri_indices.len() / 3;
    let mut flip_bytes: Vec<u8> = match setup.triangle_flips.clone() {
        Some(v) => v,
        None => triangle_flips(scd.sim_mesh),
    };
    flip_bytes.resize(num_tris.div_ceil(8), 0);

    let mut members = vec![
        member("simulationInfo", sim_info),
        member("particleDatas", HkxValue::Array(particle_values)),
        member(
            "fixedParticles",
            HkxValue::Array(fixed_indices.iter().map(|&i| HkxValue::U16(i)).collect()),
        ),
        member(
            "triangleIndices",
            HkxValue::Array(
                tri_indices
                    .iter()
                    .map(|&i| HkxValue::U16(i as u16))
                    .collect(),
            ),
        ),
        member(
            "triangleFlips",
            HkxValue::Array(flip_bytes.into_iter().map(HkxValue::U8).collect()),
        ),
        member("totalMass", HkxValue::F32(total_mass)),
        member("collidableTransformMap", ctm),
        member(
            "perInstanceCollidables",
            HkxValue::Array(collidable_names.into_iter().map(pending_ptr).collect()),
        ),
        member(
            "staticConstraintSets",
            HkxValue::Array(
                batched_constraint_names
                    .into_iter()
                    .map(pending_ptr)
                    .collect(),
            ),
        ),
        member("doNormals", HkxValue::Bool(setup.do_normals)),
        member(
            "simClothPoses",
            HkxValue::Array(
                Some(pose_name)
                    .filter(|n| !n.is_empty())
                    .into_iter()
                    .map(pending_ptr)
                    .collect(),
            ),
        ),
    ];
    // Vanilla values for what the setup does not model; members captured by reverse (or set by
    // synthetic fixtures) replace them.
    let defaults = vec![
        member("antiPinchConstraintSets", HkxValue::Array(vec![])),
        member("actions", HkxValue::Array(vec![])),
        member(
            "staticCollisionMasks",
            HkxValue::Array(
                (0..n_particles)
                    .map(|p| {
                        // Fixed particles never collide (vanilla mask 0).
                        HkxValue::U32(if fixed_indices.binary_search(&(p as u16)).is_ok() { 0 } else { collision_mask })
                    })
                    .collect(),
            ),
        ),
        member(
            "perParticlePinchDetectionEnabledFlags",
            HkxValue::Array(vec![HkxValue::Bool(false); n_particles]),
        ),
        member("collidablePinchingDatas", HkxValue::Array(pinching)),
        member("minPinchedParticleIndex", HkxValue::U16(0)),
        member("maxPinchedParticleIndex", HkxValue::U16(0)),
        member(
            "maxCollisionPairs",
            HkxValue::U32(((n_particles - fixed_indices.len()) as u32) * collision_mask.count_ones()),
        ),
        member("maxParticleRadius", HkxValue::F32(max_radius)),
        member("landscapeCollisionData", landscape),
        member("numLandscapeCollidableParticles", HkxValue::U32(0)),
        member("transferMotionData", transfer),
    ];
    // Semantically modeled members win over passthrough; passthrough wins over the defaults.
    let mut passthrough_members = passthrough_members;
    passthrough_members.retain(|p| !members.iter().any(|m| m.name == p.name));
    members.extend(
        defaults
            .into_iter()
            .filter(|d| !passthrough_members.iter().any(|p| p.name == d.name)),
    );
    members.extend(passthrough_members);

    let (sc_obj, sc_obj_name) = ctx.add_object("hclSimClothData");
    add_string(sc_obj, "name", &sc_name);
    sc_obj.members.extend(members);
    ctx.sim_cloth_data[ci].sim_cloth_object_name = sc_obj_name;
}

/// Object order depth-first from the root container (vanilla packfile order: root, cloth data, sim
/// cloth, collidables, constraint sets, pose, buffers, transform sets, operators, states, skeleton),
/// for `HkxFile::reorder_objects_remap_pointers`.
pub fn vanilla_object_order(objects: &[HkxObject]) -> Vec<usize> {
    fn targets(value: &HkxValue, out: &mut Vec<usize>) {
        match value {
            HkxValue::Pointer(Some(i)) => out.push(*i),
            HkxValue::Array(items) => items.iter().for_each(|v| targets(v, out)),
            HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => {
                members.iter().for_each(|m| targets(&m.value, out))
            }
            _ => {}
        }
    }
    let roots = objects
        .iter()
        .rposition(|o| o.class_name == "hkRootLevelContainer");
    let mut order = Vec::with_capacity(objects.len());
    let mut seen = vec![false; objects.len()];
    let mut stack: Vec<usize> = roots.into_iter().collect();
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        order.push(i);
        let mut children = Vec::new();
        objects[i]
            .members
            .iter()
            .for_each(|m| targets(&m.value, &mut children));
        stack.extend(
            children
                .into_iter()
                .rev()
                .filter(|&c| c < objects.len() && !seen[c]),
        );
    }
    order.extend((0..objects.len()).filter(|&i| !seen[i]));
    order
}

/// Unknown names become null pointers.
fn resolve_pointers(
    mut objects: Vec<HkxObject>,
    name_to_index: &HashMap<String, usize>,
) -> Vec<HkxObject> {
    for obj in &mut objects {
        for member in &mut obj.members {
            resolve_value(&mut member.value, name_to_index);
        }
    }
    objects
}

fn resolve_value(value: &mut HkxValue, name_to_index: &HashMap<String, usize>) {
    match value {
        HkxValue::PendingPtr(name) => {
            let resolved = name_to_index.get(name.as_str()).copied();
            *value = HkxValue::Pointer(resolved);
        }
        HkxValue::Array(items) => {
            for item in items.iter_mut() {
                resolve_value(item, name_to_index);
            }
        }
        HkxValue::Object(members) => {
            for m in members.iter_mut() {
                resolve_value(&mut m.value, name_to_index);
            }
        }
        _ => {}
    }
}

fn dist3(a: [f32; 4], b: [f32; 4]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[cfg(test)]
mod tests {
    /// Vanilla femalehair04.nif's tapered capsule: d, lVec, dVec and tanThetaVecNeg as stored.
    #[test]
    fn tapered_capsule_matches_vanilla_fo4() {
        let members = super::tapered_capsule_shape_members([-2.9998727, 2.354455, -9.4553645e-5, 0.0], [3.7291784, 0.75195825, -4.0196923e-5, 0.0], 3.5288048, 5.081479);
        let get = |n: &str| match &members.iter().find(|m| m.name == n).unwrap().value {
            crate::hkx::types::HkxValue::F32List(v) => v.clone(),
            crate::hkx::types::HkxValue::F32(v) => vec![*v],
            other => panic!("{other:?}"),
        };
        let close = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        assert!(close(&get("d"), &[15.720985]), "{:?}", get("d"));
        assert!(close(&get("lVec"), &[6.9172344; 4]), "{:?}", get("lVec"));
        assert!(close(&get("dVec"), &[15.720985; 4]), "{:?}", get("dVec"));
        assert!(close(&get("tanThetaVecNeg"), &[-0.23034243; 4]), "{:?}", get("tanThetaVecNeg"));
        assert!(close(&get("coneApex"), &[-18.29317, 5.996493, -0.00021809165, 0.0]));
    }
}
