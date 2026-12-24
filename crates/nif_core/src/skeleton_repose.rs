//! Repose a creature `skeleton.nif` into the FO4 inverse-bind rest pose.
//!
//! Every skinned bone must satisfy `bone_world @ bone_bind == IDENTITY` (`bone_bind` is the skin->bone matrix in
//! the body mesh's `BSSkin::BoneData`). The repose sets `world = inverse(bind)` per skinned bone and derives
//! `local = inverse(parent_world) @ world`; [`rebind_skin_to_skeleton`] restores the invariant from the mesh side.
//!
//! Matrix convention: the NIF rotation struct `m11..m33` maps to `M[r][c]` as `M[0][0]=m11, M[0][1]=m21,
//! M[0][2]=m31, M[1][0]=m12, ...`, and `world = parent_world @ local` with column vectors.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::model::{NifBlock, NifFile, NifValue};

/// A 4×4 affine transform, row-major (`m[row][col]`), bottom row `[0,0,0,1]`.
pub type BindMatrix = [[f64; 4]; 4];

#[derive(Debug, Clone, Copy, Default)]
pub struct ReposeReport {
    pub skinned_bones: usize,
    pub reposed: usize,
    pub already_consistent: usize,
}

/// Per-bone bind (skin->bone) matrices keyed by bone name: `BSSkin::BoneData.Bone List[i]` for the bone at
/// `BSSkin::Instance.Bones[i]`. Scale is ignored (rotation and translation only).
pub fn collect_bind_matrices_by_name(nif: &NifFile) -> HashMap<String, BindMatrix> {
    let mut out: HashMap<String, BindMatrix> = HashMap::new();
    for block in &nif.blocks {
        if block.type_name != "BSSkin::Instance" {
            continue;
        }
        let Some(NifValue::Array(bone_refs)) = block.get_field("Bones") else {
            continue;
        };
        let Some(data_id) = ref_value(block.get_field("Data")) else {
            continue;
        };
        let Some(data) = nif.get_block(data_id) else {
            continue;
        };
        let Some(NifValue::Array(bone_list)) = data.get_field("Bone List") else {
            continue;
        };
        for (i, bone_ref) in bone_refs.iter().enumerate() {
            let Some(bone_id) = ref_value(Some(bone_ref)) else {
                continue;
            };
            let Some(name) = nif.get_block(bone_id).and_then(node_name) else {
                continue;
            };
            let Some(NifValue::Struct(entry)) = bone_list.get(i) else {
                continue;
            };
            let rot = sget(entry, "Rotation")
                .map(read_rotation)
                .unwrap_or_else(identity3);
            let trans = sget(entry, "Translation")
                .map(read_translation)
                .unwrap_or([0.0; 3]);
            out.entry(name)
                .or_insert_with(|| rot_trans_to_mat4(rot, trans));
        }
    }
    out
}

/// Counts `(consistent, skinned_total)` skinned bones whose `world @ bind` is within `tol` of the identity.
pub fn skeleton_bind_consistency(
    skel: &NifFile,
    bind_by_name: &HashMap<String, BindMatrix>,
    tol: f64,
) -> (usize, usize) {
    let (order, parents) = node_order_and_parents(skel);
    let mut world: HashMap<usize, BindMatrix> = HashMap::new();
    let mut consistent = 0usize;
    let mut total = 0usize;
    for &bid in &order {
        let block = &skel.blocks[bid];
        let local = local_of(block);
        let parent_world = parents
            .get(&bid)
            .and_then(|p| world.get(p))
            .copied()
            .unwrap_or_else(identity4);
        let current_world = mat4_mul(&parent_world, &local);
        world.insert(bid, current_world);
        if let Some(bind) = node_name(block).and_then(|n| bind_by_name.get(&n)) {
            total += 1;
            if max_identity_residual(&mat4_mul(&current_world, bind)) <= tol {
                consistent += 1;
            }
        }
    }
    (consistent, total)
}

/// Translation of `world(bone) @ bind` for every bind that names a node in `skel`, case-insensitively (the
/// engine's own bone lookup ignores case). A coherent skin yields one repeated vector.
pub fn skeleton_bind_offsets(
    skel: &NifFile,
    bind_by_name: &HashMap<String, BindMatrix>,
) -> Vec<[f64; 3]> {
    let worlds = skeleton_world_by_name(skel);
    bind_by_name
        .iter()
        .filter_map(|(name, bind)| {
            let world = worlds.get(&name.to_ascii_lowercase())?;
            let residual = mat4_mul(world, bind);
            Some([residual[0][3], residual[1][3], residual[2][3]])
        })
        .collect()
}

/// Max per-component residual spread for one common rigid offset (scorched source ~2.9; broken skeletons 100 to 240).
const UNIFORM_RESIDUAL_DEV_TOL: f64 = 5.0;
/// Smallest common offset treated as a binding convention rather than float noise.
const CONVENTION_MIN_OFFSET: f64 = 10.0;

/// Detects a binding-convention offset: every skinned bone's `world @ bind` equals the same large rigid
/// offset. FO4's humanoid assets have it (~120.84 on every bone) and the engine resolves it at skinning
/// time; reposing would shift every bone by that offset and smear the actor.
fn uniform_convention_offset(residuals: &[BindMatrix]) -> bool {
    let Some(first) = residuals.first() else {
        return false;
    };
    let mut median = *first;
    for i in 0..3 {
        for j in 0..4 {
            let mut vals: Vec<f64> = residuals.iter().map(|r| r[i][j]).collect();
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            median[i][j] = vals[vals.len() / 2];
        }
    }
    let spread = residuals
        .iter()
        .map(|r| {
            let mut d = 0.0_f64;
            for i in 0..3 {
                for j in 0..4 {
                    d = d.max((r[i][j] - median[i][j]).abs());
                }
            }
            d
        })
        .fold(0.0_f64, f64::max);
    spread <= UNIFORM_RESIDUAL_DEV_TOL && max_identity_residual(&median) >= CONVENTION_MIN_OFFSET
}

fn collect_residuals(
    skel: &NifFile,
    bind_by_name: &HashMap<String, BindMatrix>,
) -> Vec<BindMatrix> {
    let (order, parents) = node_order_and_parents(skel);
    let mut world: HashMap<usize, BindMatrix> = HashMap::new();
    let mut residuals = Vec::new();
    for &bid in &order {
        let block = &skel.blocks[bid];
        let parent_world = parents
            .get(&bid)
            .and_then(|p| world.get(p))
            .copied()
            .unwrap_or_else(identity4);
        let current_world = mat4_mul(&parent_world, &local_of(block));
        world.insert(bid, current_world);
        if let Some(bind) = node_name(block).and_then(|n| bind_by_name.get(&n)) {
            residuals.push(mat4_mul(&current_world, bind));
        }
    }
    residuals
}

/// Repose `skel` in place so every skinned bone satisfies `world @ bind == I`. Bones within `tol`, non-skinned
/// nodes, and a skeleton whose residual field is one common large rigid offset (see
/// [`uniform_convention_offset`]) are left untouched.
pub fn repose_skeleton_to_inverse_bind(
    skel: &mut NifFile,
    bind_by_name: &HashMap<String, BindMatrix>,
    tol: f64,
) -> ReposeReport {
    let residuals = collect_residuals(skel, bind_by_name);
    if uniform_convention_offset(&residuals) {
        return ReposeReport {
            skinned_bones: residuals.len(),
            reposed: 0,
            already_consistent: residuals.len(),
        };
    }

    let (order, parents) = node_order_and_parents(skel);
    let mut world: HashMap<usize, BindMatrix> = HashMap::new();
    let mut report = ReposeReport::default();

    for &bid in &order {
        let (name, local) = {
            let block = &skel.blocks[bid];
            (node_name(block), local_of(block))
        };
        let parent_world = parents
            .get(&bid)
            .and_then(|p| world.get(p))
            .copied()
            .unwrap_or_else(identity4);
        let current_world = mat4_mul(&parent_world, &local);

        let bind = name.as_ref().and_then(|n| bind_by_name.get(n));
        let Some(bind) = bind else {
            world.insert(bid, current_world);
            continue;
        };

        report.skinned_bones += 1;
        if max_identity_residual(&mat4_mul(&current_world, bind)) <= tol {
            report.already_consistent += 1;
            world.insert(bid, current_world);
            continue;
        }

        match (
            mat4_affine_inverse(bind),
            mat4_affine_inverse(&parent_world),
        ) {
            (Some(desired_world), Some(inv_parent)) => {
                let new_local = mat4_mul(&inv_parent, &desired_world);
                set_local(&mut skel.blocks[bid], &new_local);
                world.insert(bid, desired_world);
                report.reposed += 1;
            }
            _ => {
                world.insert(bid, current_world);
            }
        }
    }

    report
}

#[derive(Debug, Clone, Default)]
pub struct RebindReport {
    pub rebound: usize,
    /// Bound bone names with no node in the target skeleton; their binds are untouched.
    pub unmatched: Vec<String>,
}

/// Rebinds a mesh's skin to `skeleton`'s rest pose (`bind := inverse(world)`), the dual of
/// [`repose_skeleton_to_inverse_bind`] for skeletons that cannot be modified. Lookup is case-insensitive
/// (FO4 spells `SPINE1`, the translation maps emit `Spine1`); bones with no same-named node keep their bind.
pub fn rebind_skin_to_skeleton(nif: &mut NifFile, skeleton: &NifFile) -> RebindReport {
    let worlds = skeleton_world_by_name(skeleton);
    let mut report = RebindReport::default();
    move_skin_space_to_model_space(nif, false);

    // Resolve binds first: `nif` cannot be read while its BoneData blocks are mutated.
    let mut writes: Vec<(usize, usize, BindMatrix)> = Vec::new();
    for block in &nif.blocks {
        if block.type_name != "BSSkin::Instance" {
            continue;
        }
        let Some(NifValue::Array(bones)) = block.get_field("Bones") else {
            continue;
        };
        let Some(data_id) = ref_value(block.get_field("Data")) else {
            continue;
        };
        for (index, bone) in bones.iter().enumerate() {
            let Some(name) = ref_value(Some(bone))
                .and_then(|id| nif.get_block(id))
                .and_then(node_name)
            else {
                continue;
            };
            match worlds
                .get(&name.to_ascii_lowercase())
                .and_then(mat4_affine_inverse)
            {
                Some(bind) => writes.push((data_id, index, bind)),
                None => report.unmatched.push(name),
            }
        }
    }

    for (data_id, index, bind) in writes {
        let Some(data) = nif.blocks.get_mut(data_id) else {
            continue;
        };
        let Some(NifValue::Array(bone_list)) = data.fields.get_mut("Bone List") else {
            continue;
        };
        let Some(NifValue::Struct(entry)) = bone_list.get_mut(index) else {
            continue;
        };
        let rot = [
            [bind[0][0], bind[0][1], bind[0][2]],
            [bind[1][0], bind[1][1], bind[1][2]],
            [bind[2][0], bind[2][1], bind[2][2]],
        ];
        let rot_value = write_rotation_value(entry.get("Rotation"), rot);
        entry.insert("Rotation".to_string(), rot_value);
        let trans_value = write_translation_value(
            entry.get("Translation"),
            [bind[0][3], bind[1][3], bind[2][3]],
        );
        entry.insert("Translation".to_string(), trans_value);
        report.rebound += 1;
    }

    // The mesh's own bone nodes still hold source locals; pull them onto the same rest pose.
    if report.rebound > 0 {
        let binds = collect_bind_matrices_by_name(nif);
        repose_skeleton_to_inverse_bind(nif, &binds, 1e-4);
        refit_bone_bounds(nif);
    }

    report.unmatched.sort();
    report.unmatched.dedup();
    report
}

/// FO4 culls a skinned shape by its `BoneData` spheres, each in its bone's space (vanilla: centre = bbox
/// centre of `bind * v` over the bone's vertices). The rebind changes the binds, so the spheres are rebuilt;
/// a model-space sphere lands ~20 units off and the shape is culled.
pub(crate) fn refit_bone_bounds(nif: &mut NifFile) {
    let mut writes: Vec<(usize, usize, [f64; 3], f64)> = Vec::new();
    for skin in nif.blocks.iter().filter(|block| block.type_name == "BSSkin::Instance") {
        let Some(data_id) = ref_value(skin.get_field("Data")) else { continue };
        let Some(NifValue::Array(bone_list)) = nif.get_block(data_id).and_then(|data| data.get_field("Bone List")) else {
            continue;
        };
        let mut points: Vec<Vec<[f64; 3]>> = vec![Vec::new(); bone_list.len()];
        for shape in nif.blocks.iter().filter(|shape| ref_value(shape.get_field("Skin")) == Some(skin.block_id)) {
            let Some(NifValue::Array(vertices)) = shape.get_field("Vertex Data") else { continue };
            for vertex in vertices {
                let NifValue::Struct(fields) = vertex else { continue };
                let (Some(position), Some(NifValue::Array(weights)), Some(NifValue::Array(indices))) =
                    (fields.get("Vertex").map(read_translation), fields.get("Bone Weights"), fields.get("Bone Indices"))
                else {
                    continue;
                };
                for (weight, index) in weights.iter().zip(indices) {
                    if let (Some(weight), Some(index)) = (num(weight), num(index))
                        && weight > 0.0
                        && let Some(bucket) = points.get_mut(index as usize)
                    {
                        bucket.push(position);
                    }
                }
            }
        }
        for (index, (entry, bone_points)) in bone_list.iter().zip(&points).enumerate() {
            let NifValue::Struct(entry) = entry else { continue };
            if bone_points.is_empty() {
                continue;
            }
            let rotation = sget(entry, "Rotation").map(read_rotation).unwrap_or_else(identity3);
            let translation = sget(entry, "Translation").map(read_translation).unwrap_or([0.0; 3]);
            let local: Vec<[f64; 3]> = bone_points
                .iter()
                .map(|p| [0, 1, 2].map(|i| (0..3).map(|j| rotation[i][j] * p[j]).sum::<f64>() + translation[i]))
                .collect();
            let lo = [0, 1, 2].map(|i| local.iter().map(|p| p[i]).fold(f64::INFINITY, f64::min));
            let hi = [0, 1, 2].map(|i| local.iter().map(|p| p[i]).fold(f64::NEG_INFINITY, f64::max));
            let center = [0, 1, 2].map(|i| (lo[i] + hi[i]) * 0.5);
            let radius = local
                .iter()
                .map(|p| (0..3).map(|i| (p[i] - center[i]).powi(2)).sum::<f64>().sqrt())
                .fold(0.0, f64::max);
            writes.push((data_id, index, center, radius));
        }
    }
    for (data_id, index, center, radius) in writes {
        let Some(NifValue::Array(bone_list)) = nif.blocks[data_id].fields.get_mut("Bone List") else { continue };
        let Some(NifValue::Struct(entry)) = bone_list.get_mut(index) else { continue };
        let mut sphere = match entry.get("Bounding Sphere") {
            Some(NifValue::Struct(sphere)) => sphere.clone(),
            _ => IndexMap::new(),
        };
        let center_value = write_translation_value(sphere.get("Center").or(Some(&NifValue::Vec3([0.0; 3]))), center);
        sphere.insert("Center".to_string(), center_value);
        sphere.insert("Radius".to_string(), NifValue::Float(radius));
        entry.insert("Bounding Sphere".to_string(), NifValue::Struct(sphere));
    }
}

/// Skins that bind in a bone's frame (Skyrim hair on `NPC Head`) need their vertices moved to model space first:
/// when every bone's `node_world @ bind` agrees on a pure translation, vertices move by it and binds take the
/// inverse shift (a second call is a no-op). `legacy_head`: an FNV/FO3 head-only shape is already in model space,
/// so only its binds follow the node.
pub(crate) fn move_skin_space_to_model_space(nif: &mut NifFile, legacy_head: bool) {
    let node_worlds = skeleton_world_by_name(nif);
    // Skyrim bodies keep a shape translation their skinning ignores; FO4 skins from an identity shape
    // transform, so the rebound model-space vertices get it.
    let skinned_shapes = nif
        .blocks
        .iter()
        .filter(|shape| ref_value(shape.get_field("Skin")).is_some_and(|skin| nif.get_block(skin).is_some_and(|skin| skin.type_name == "BSSkin::Instance")))
        .map(|shape| shape.block_id)
        .collect::<Vec<_>>();
    for shape in skinned_shapes {
        set_local(&mut nif.blocks[shape], &identity4());
    }
    let mut moves: Vec<(usize, BindMatrix)> = Vec::new();
    let mut shifted_binds: Vec<(usize, BindMatrix)> = Vec::new();
    for block in &nif.blocks {
        if block.type_name != "BSSkin::Instance" {
            continue;
        }
        let (Some(NifValue::Array(bones)), Some(data_id)) =
            (block.get_field("Bones"), ref_value(block.get_field("Data")))
        else {
            continue;
        };
        let Some(NifValue::Array(bone_list)) =
            nif.get_block(data_id).and_then(|data| data.get_field("Bone List"))
        else {
            continue;
        };
        let frames = bones
            .iter()
            .zip(bone_list)
            .filter_map(|(bone, entry)| {
                let name = ref_value(Some(bone)).and_then(|id| nif.get_block(id)).and_then(node_name)?;
                let world = node_worlds.get(&name.to_ascii_lowercase())?;
                let NifValue::Struct(entry) = entry else {
                    return None;
                };
                let bind = rot_trans_to_mat4(
                    sget(entry, "Rotation").map(read_rotation).unwrap_or_else(identity3),
                    sget(entry, "Translation").map(read_translation).unwrap_or([0.0; 3]),
                );
                Some((bind, mat4_mul(world, &bind)))
            })
            .collect::<Vec<_>>();
        let Some((_, first)) = frames.first() else {
            continue;
        };
        let near_identity = |m: &BindMatrix, tolerance: f64| (0..3).all(|i| (0..4).all(|j| (m[i][j] - f64::from(i == j)).abs() < tolerance));
        let bones_agree = frames
            .iter()
            .all(|(_, m)| (0..3).all(|i| (0..4).all(|j| (m[i][j] - first[i][j]).abs() < 0.05)));
        // Skyrim FaceGen hair and beards also weight `NPC Spine2`, whose FaceGen node is not at the joint its bind
        // names, so the bones never agree; an identity bind still says the skin space is that bone's own frame.
        let Some(first) = (if bones_agree { Some(first) } else { frames.iter().find(|(bind, _)| near_identity(bind, 1e-4)).map(|(_, frame)| frame) }) else {
            continue;
        };
        if near_identity(first, 1e-3) {
            continue;
        }
        let head_only = legacy_head
            && bones.iter().all(|bone| {
                ref_value(Some(bone)).and_then(|id| nif.get_block(id)).and_then(node_name).is_some_and(|name| name.eq_ignore_ascii_case("head"))
            });
        // A shape authored under a rotated node (FNV power armour pauldrons) skins from a rotated frame: its
        // vertices and binds move to model space together.
        if !head_only {
            for shape in nif.blocks.iter().filter(|shape| ref_value(shape.get_field("Skin")) == Some(block.block_id)) {
                moves.push((shape.block_id, *first));
            }
        }
        shifted_binds.push((data_id, *first));
    }
    shifted_binds.dedup_by_key(|(data_id, _)| *data_id);
    for (data_id, offset) in shifted_binds {
        let Some(inverse) = mat4_affine_inverse(&offset) else { continue };
        let Some(NifValue::Array(bone_list)) = nif.blocks[data_id].fields.get_mut("Bone List") else {
            continue;
        };
        for entry in bone_list.iter_mut() {
            let NifValue::Struct(entry) = entry else { continue };
            let bind = rot_trans_to_mat4(
                sget(entry, "Rotation").map(read_rotation).unwrap_or_else(identity3),
                sget(entry, "Translation").map(read_translation).unwrap_or([0.0; 3]),
            );
            let moved = mat4_mul(&bind, &inverse);
            let rotation = write_rotation_value(entry.get("Rotation"), [0, 1, 2].map(|i| [moved[i][0], moved[i][1], moved[i][2]]));
            entry.insert("Rotation".to_string(), rotation);
            let translation = write_translation_value(entry.get("Translation"), [moved[0][3], moved[1][3], moved[2][3]]);
            entry.insert("Translation".to_string(), translation);
        }
    }
    for (shape_id, offset) in moves {
        let shape = &mut nif.blocks[shape_id];
        let apply = |p: [f64; 3], w: f64| [0, 1, 2].map(|i| offset[i][0] * p[0] + offset[i][1] * p[1] + offset[i][2] * p[2] + offset[i][3] * w);
        let moved = |value: &NifValue| write_translation_value(Some(value), apply(read_translation(value), 1.0));
        let turned = |value: &NifValue| {
            let d = apply(read_translation(value), 0.0);
            let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
            write_translation_value(Some(value), if len > 1e-9 { d.map(|c| c / len) } else { d })
        };
        if let Some(NifValue::Array(vertices)) = shape.fields.get_mut("Vertex Data") {
            for vertex in vertices.iter_mut() {
                let NifValue::Struct(fields) = vertex else { continue };
                if let Some(position) = fields.get("Vertex").map(moved) {
                    fields.insert("Vertex".to_string(), position);
                }
                for key in ["Normal", "Tangent"] {
                    if let Some(direction) = fields.get(key).map(turned) {
                        fields.insert(key.to_string(), direction);
                    }
                }
                let keys = ["Bitangent X", "Bitangent Y", "Bitangent Z"];
                if let [Some(x), Some(y), Some(z)] = keys.map(|k| fields.get(k).and_then(num)) {
                    let b = read_translation(&turned(&NifValue::Vec3([x as f32, y as f32, z as f32])));
                    for (k, c) in keys.iter().zip(b) {
                        fields.insert(k.to_string(), NifValue::Float(c));
                    }
                }
            }
        }
        if let Some(NifValue::Struct(sphere)) = shape.fields.get_mut("Bounding Sphere")
            && let Some(center) = sphere.get("Center").map(moved)
        {
            sphere.insert("Center".to_string(), center);
        }
    }
}

/// World transform of every skeleton node keyed by lowercased name; the first occurrence wins.
pub(crate) fn skeleton_world_by_name(skel: &NifFile) -> HashMap<String, BindMatrix> {
    let (order, parents) = node_order_and_parents(skel);
    let mut world: HashMap<usize, BindMatrix> = HashMap::new();
    let mut by_name: HashMap<String, BindMatrix> = HashMap::new();
    for &bid in &order {
        let block = &skel.blocks[bid];
        let parent_world = parents
            .get(&bid)
            .and_then(|p| world.get(p))
            .copied()
            .unwrap_or_else(identity4);
        let current = mat4_mul(&parent_world, &local_of(block));
        world.insert(bid, current);
        if let Some(name) = node_name(block) {
            by_name.entry(name.to_ascii_lowercase()).or_insert(current);
        }
    }
    by_name
}

/// Node block ids (every `NiNode` and subtype) in parent-before-child order, plus a child -> parent map.
pub(crate) fn node_order_and_parents(skel: &NifFile) -> (Vec<usize>, HashMap<usize, usize>) {
    let nodes = skel.find_blocks("NiNode");
    let node_set: HashSet<usize> = nodes.iter().copied().collect();

    let mut parents: HashMap<usize, usize> = HashMap::new();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for &bid in &nodes {
        if let Some(NifValue::Array(kids)) = skel.blocks[bid].get_field("Children") {
            for kid in kids {
                let Some(cid) = ref_value(Some(kid)) else {
                    continue;
                };
                if node_set.contains(&cid) {
                    parents.entry(cid).or_insert(bid);
                    children.entry(bid).or_default().push(cid);
                }
            }
        }
    }

    let mut order: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut visited: HashSet<usize> = HashSet::new();
    let mut stack: Vec<usize> = nodes
        .iter()
        .copied()
        .filter(|n| !parents.contains_key(n))
        .rev()
        .collect();
    let mut all_iter = nodes.iter().copied();
    loop {
        while let Some(node) = stack.pop() {
            if !visited.insert(node) {
                continue;
            }
            order.push(node);
            if let Some(kids) = children.get(&node) {
                for &kid in kids.iter().rev() {
                    if !visited.contains(&kid) {
                        stack.push(kid);
                    }
                }
            }
        }
        match all_iter.find(|n| !visited.contains(n)) {
            Some(n) => stack.push(n),
            None => break,
        }
    }

    (order, parents)
}

fn node_name(block: &NifBlock) -> Option<String> {
    match block.get_field("Name") {
        Some(NifValue::String(s)) => Some(s.trim_end_matches('\0').to_string()),
        _ => None,
    }
}

pub(crate) fn local_of(block: &NifBlock) -> BindMatrix {
    let rot = block
        .get_field("Rotation")
        .map(read_rotation)
        .unwrap_or_else(identity3);
    let trans = block
        .get_field("Translation")
        .map(read_translation)
        .unwrap_or([0.0; 3]);
    rot_trans_to_mat4(rot, trans)
}

/// Writes a local 4x4 affine back onto a node in its stored form (`Struct`, or the rare `Matrix33`/`Vec3`).
/// Scale is left untouched.
pub(crate) fn set_local(block: &mut NifBlock, m: &BindMatrix) {
    let rot = [
        [m[0][0], m[0][1], m[0][2]],
        [m[1][0], m[1][1], m[1][2]],
        [m[2][0], m[2][1], m[2][2]],
    ];
    let trans = [m[0][3], m[1][3], m[2][3]];
    let rot_val = write_rotation_value(block.get_field("Rotation"), rot);
    block.set_field("Rotation", rot_val);
    let trans_val = write_translation_value(block.get_field("Translation"), trans);
    block.set_field("Translation", trans_val);
}

fn read_rotation(value: &NifValue) -> [[f64; 3]; 3] {
    match value {
        // In-memory Matrix33 variant: A[i][j] already equals the math M[i][j].
        NifValue::Matrix33(a) => [
            [a[0][0] as f64, a[0][1] as f64, a[0][2] as f64],
            [a[1][0] as f64, a[1][1] as f64, a[1][2] as f64],
            [a[2][0] as f64, a[2][1] as f64, a[2][2] as f64],
        ],
        // On-disk struct form: M[0]=[m11,m21,m31], M[1]=[m12,m22,m32], M[2]=[m13,m23,m33].
        NifValue::Struct(fields) => {
            let g = |key: &str, default: f64| sget(fields, key).and_then(num).unwrap_or(default);
            [
                [g("m11", 1.0), g("m21", 0.0), g("m31", 0.0)],
                [g("m12", 0.0), g("m22", 1.0), g("m32", 0.0)],
                [g("m13", 0.0), g("m23", 0.0), g("m33", 1.0)],
            ]
        }
        _ => identity3(),
    }
}

fn read_translation(value: &NifValue) -> [f64; 3] {
    match value {
        NifValue::Vec3(v) => [v[0] as f64, v[1] as f64, v[2] as f64],
        NifValue::Struct(fields) => [
            sget(fields, "x").and_then(num).unwrap_or(0.0),
            sget(fields, "y").and_then(num).unwrap_or(0.0),
            sget(fields, "z").and_then(num).unwrap_or(0.0),
        ],
        _ => [0.0; 3],
    }
}

fn write_rotation_value(existing: Option<&NifValue>, rot: [[f64; 3]; 3]) -> NifValue {
    match existing {
        Some(NifValue::Matrix33(_)) => NifValue::Matrix33([
            [rot[0][0] as f32, rot[0][1] as f32, rot[0][2] as f32],
            [rot[1][0] as f32, rot[1][1] as f32, rot[1][2] as f32],
            [rot[2][0] as f32, rot[2][1] as f32, rot[2][2] as f32],
        ]),
        Some(NifValue::Struct(existing)) => {
            let mut fields = existing.clone();
            let pairs = [
                ("m11", rot[0][0]),
                ("m21", rot[0][1]),
                ("m31", rot[0][2]),
                ("m12", rot[1][0]),
                ("m22", rot[1][1]),
                ("m32", rot[1][2]),
                ("m13", rot[2][0]),
                ("m23", rot[2][1]),
                ("m33", rot[2][2]),
            ];
            for (key, val) in pairs {
                set_struct_num(&mut fields, key, val);
            }
            NifValue::Struct(fields)
        }
        _ => {
            let mut fields = IndexMap::new();
            let pairs = [
                ("m11", rot[0][0]),
                ("m21", rot[0][1]),
                ("m31", rot[0][2]),
                ("m12", rot[1][0]),
                ("m22", rot[1][1]),
                ("m32", rot[1][2]),
                ("m13", rot[2][0]),
                ("m23", rot[2][1]),
                ("m33", rot[2][2]),
            ];
            for (key, val) in pairs {
                fields.insert(key.to_string(), NifValue::Float(val));
            }
            NifValue::Struct(fields)
        }
    }
}

fn write_translation_value(existing: Option<&NifValue>, trans: [f64; 3]) -> NifValue {
    match existing {
        Some(NifValue::Vec3(_)) => {
            NifValue::Vec3([trans[0] as f32, trans[1] as f32, trans[2] as f32])
        }
        Some(NifValue::Struct(existing)) => {
            let mut fields = existing.clone();
            for (key, val) in [("x", trans[0]), ("y", trans[1]), ("z", trans[2])] {
                set_struct_num(&mut fields, key, val);
            }
            NifValue::Struct(fields)
        }
        _ => {
            let mut fields = IndexMap::new();
            for (key, val) in [("x", trans[0]), ("y", trans[1]), ("z", trans[2])] {
                fields.insert(key.to_string(), NifValue::Float(val));
            }
            NifValue::Struct(fields)
        }
    }
}

fn bare_name(key: &str) -> &str {
    key.split(':').next().unwrap_or(key)
}

fn sget<'a>(fields: &'a IndexMap<String, NifValue>, key: &str) -> Option<&'a NifValue> {
    if let Some(v) = fields.get(key) {
        return Some(v);
    }
    fields
        .iter()
        .find(|(k, _)| bare_name(k) == key)
        .map(|(_, v)| v)
}

fn set_struct_num(fields: &mut IndexMap<String, NifValue>, key: &str, val: f64) {
    if fields.contains_key(key) {
        fields.insert(key.to_string(), NifValue::Float(val));
        return;
    }
    if let Some(existing) = fields.keys().find(|k| bare_name(k) == key).cloned() {
        fields.insert(existing, NifValue::Float(val));
        return;
    }
    fields.insert(key.to_string(), NifValue::Float(val));
}

fn num(value: &NifValue) -> Option<f64> {
    match value {
        NifValue::Float(f) => Some(*f),
        NifValue::Int(i) => Some(*i as f64),
        NifValue::UInt(u) => Some(*u as f64),
        _ => None,
    }
}

fn ref_value(value: Option<&NifValue>) -> Option<usize> {
    match value? {
        NifValue::Ref(r) if *r >= 0 => Some(*r as usize),
        NifValue::Int(i) if *i >= 0 => Some(*i as usize),
        NifValue::UInt(u) => Some(*u as usize),
        _ => None,
    }
}

fn identity3() -> [[f64; 3]; 3] {
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
}

fn identity4() -> BindMatrix {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn rot_trans_to_mat4(rot: [[f64; 3]; 3], trans: [f64; 3]) -> BindMatrix {
    [
        [rot[0][0], rot[0][1], rot[0][2], trans[0]],
        [rot[1][0], rot[1][1], rot[1][2], trans[1]],
        [rot[2][0], rot[2][1], rot[2][2], trans[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

pub(crate) fn mat4_mul(a: &BindMatrix, b: &BindMatrix) -> BindMatrix {
    let mut out = [[0.0_f64; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j] + a[i][3] * b[3][j];
        }
    }
    out
}

/// Inverse of an affine 4x4 via the 3x3 adjugate, baked scale included. `None` when the linear part is singular.
pub(crate) fn mat4_affine_inverse(m: &BindMatrix) -> Option<BindMatrix> {
    let a = [
        [m[0][0], m[0][1], m[0][2]],
        [m[1][0], m[1][1], m[1][2]],
        [m[2][0], m[2][1], m[2][2]],
    ];
    let det = a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0]);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv_det = 1.0 / det;
    let inv = [
        [
            (a[1][1] * a[2][2] - a[1][2] * a[2][1]) * inv_det,
            (a[0][2] * a[2][1] - a[0][1] * a[2][2]) * inv_det,
            (a[0][1] * a[1][2] - a[0][2] * a[1][1]) * inv_det,
        ],
        [
            (a[1][2] * a[2][0] - a[1][0] * a[2][2]) * inv_det,
            (a[0][0] * a[2][2] - a[0][2] * a[2][0]) * inv_det,
            (a[0][2] * a[1][0] - a[0][0] * a[1][2]) * inv_det,
        ],
        [
            (a[1][0] * a[2][1] - a[1][1] * a[2][0]) * inv_det,
            (a[0][1] * a[2][0] - a[0][0] * a[2][1]) * inv_det,
            (a[0][0] * a[1][1] - a[0][1] * a[1][0]) * inv_det,
        ],
    ];
    let t = [m[0][3], m[1][3], m[2][3]];
    let nt = [
        -(inv[0][0] * t[0] + inv[0][1] * t[1] + inv[0][2] * t[2]),
        -(inv[1][0] * t[0] + inv[1][1] * t[1] + inv[1][2] * t[2]),
        -(inv[2][0] * t[0] + inv[2][1] * t[1] + inv[2][2] * t[2]),
    ];
    Some([
        [inv[0][0], inv[0][1], inv[0][2], nt[0]],
        [inv[1][0], inv[1][1], inv[1][2], nt[1]],
        [inv[2][0], inv[2][1], inv[2][2], nt[2]],
        [0.0, 0.0, 0.0, 1.0],
    ])
}

fn max_identity_residual(m: &BindMatrix) -> f64 {
    let mut max = 0.0_f64;
    for i in 0..3 {
        for j in 0..4 {
            let id = if i == j { 1.0 } else { 0.0 };
            max = max.max((m[i][j] - id).abs());
        }
    }
    max
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_identity(m: &BindMatrix, tol: f64) -> bool {
        max_identity_residual(m) <= tol
    }

    fn rz(deg: f64) -> [[f64; 3]; 3] {
        let r = deg.to_radians();
        let (s, c) = r.sin_cos();
        [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]
    }

    fn rot_struct(m: [[f64; 3]; 3]) -> NifValue {
        let mut f = IndexMap::new();
        for (key, val) in [
            ("m11", m[0][0]),
            ("m21", m[0][1]),
            ("m31", m[0][2]),
            ("m12", m[1][0]),
            ("m22", m[1][1]),
            ("m32", m[1][2]),
            ("m13", m[2][0]),
            ("m23", m[2][1]),
            ("m33", m[2][2]),
        ] {
            f.insert(key.to_string(), NifValue::Float(val));
        }
        NifValue::Struct(f)
    }

    fn vec_struct(t: [f64; 3]) -> NifValue {
        let mut f = IndexMap::new();
        f.insert("x".to_string(), NifValue::Float(t[0]));
        f.insert("y".to_string(), NifValue::Float(t[1]));
        f.insert("z".to_string(), NifValue::Float(t[2]));
        NifValue::Struct(f)
    }

    fn add_bone(
        nif: &mut NifFile,
        name: &str,
        rot: [[f64; 3]; 3],
        trans: [f64; 3],
        children: &[usize],
    ) -> usize {
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String(name.to_string()));
        fields.insert("Translation".to_string(), vec_struct(trans));
        fields.insert("Rotation".to_string(), rot_struct(rot));
        fields.insert(
            "Num Children".to_string(),
            NifValue::UInt(children.len() as u64),
        );
        fields.insert(
            "Children".to_string(),
            NifValue::Array(children.iter().map(|c| NifValue::Ref(*c as i32)).collect()),
        );
        nif.add_block("NiNode", Some(fields))
    }

    fn target_worlds() -> (BindMatrix, BindMatrix) {
        let w_a = rot_trans_to_mat4(rz(30.0), [10.0, 0.0, 0.0]);
        let w_b = rot_trans_to_mat4(rz(75.0), [10.0, 20.0, 0.0]);
        (w_a, w_b)
    }

    fn bind_map() -> HashMap<String, BindMatrix> {
        let (w_a, w_b) = target_worlds();
        let mut map = HashMap::new();
        map.insert("BoneA".to_string(), mat4_affine_inverse(&w_a).unwrap());
        map.insert("BoneB".to_string(), mat4_affine_inverse(&w_b).unwrap());
        map
    }

    #[test]
    fn repose_fixes_broken_skeleton() {
        let mut skel = NifFile::new("fo4");
        let b = add_bone(&mut skel, "BoneB", identity3(), [0.0; 3], &[]);
        let _a = add_bone(&mut skel, "BoneA", identity3(), [0.0; 3], &[b]);
        let bind = bind_map();

        let (before, total) = skeleton_bind_consistency(&skel, &bind, REPOSE_TOL);
        assert_eq!(total, 2, "two skinned bones");
        assert_eq!(before, 0, "raw locals are inconsistent");

        let report = repose_skeleton_to_inverse_bind(&mut skel, &bind, REPOSE_TOL);
        assert_eq!(report.skinned_bones, 2);
        assert_eq!(report.reposed, 2);
        assert_eq!(report.already_consistent, 0);

        let (after, total) = skeleton_bind_consistency(&skel, &bind, REPOSE_TOL);
        assert_eq!(after, total, "all skinned bones consistent after repose");
    }

    const REPOSE_TOL: f64 = 1e-3;

    #[test]
    fn repose_skips_uniform_convention_offset() {
        // Humanoid convention: every bone's `world @ bind` is the same large offset. Must not repose even though no
        // bone satisfies `world @ bind == I`.
        let (w_a, w_b) = target_worlds();
        let offset = rot_trans_to_mat4(identity3(), [0.0, 0.0, 120.844]);
        let mut map = HashMap::new();
        map.insert(
            "BoneA".to_string(),
            mat4_mul(&mat4_affine_inverse(&w_a).unwrap(), &offset),
        );
        map.insert(
            "BoneB".to_string(),
            mat4_mul(&mat4_affine_inverse(&w_b).unwrap(), &offset),
        );

        let local_b = mat4_mul(&mat4_affine_inverse(&w_a).unwrap(), &w_b);
        let lb_rot = [
            [local_b[0][0], local_b[0][1], local_b[0][2]],
            [local_b[1][0], local_b[1][1], local_b[1][2]],
            [local_b[2][0], local_b[2][1], local_b[2][2]],
        ];
        let lb_trans = [local_b[0][3], local_b[1][3], local_b[2][3]];
        let mut skel = NifFile::new("fo4");
        let b = add_bone(&mut skel, "BoneB", lb_rot, lb_trans, &[]);
        let _a = add_bone(&mut skel, "BoneA", rz(30.0), [10.0, 0.0, 0.0], &[b]);

        let before_hashes: Vec<u64> = skel.blocks.iter().map(|b| b.content_hash()).collect();
        let report = repose_skeleton_to_inverse_bind(&mut skel, &map, REPOSE_TOL);
        assert_eq!(report.reposed, 0, "convention offset must not be reposed");
        assert_eq!(report.already_consistent, 2);
        let after_hashes: Vec<u64> = skel.blocks.iter().map(|b| b.content_hash()).collect();
        assert_eq!(before_hashes, after_hashes, "blocks must be untouched");
    }

    #[test]
    fn rotated_skin_frame_is_moved_into_model_space() {
        let mut nif = NifFile::new("fo4");
        let bone = add_bone(&mut nif, "Bip01 LPauldron", identity3(), [0.0; 3], &[]);
        let quarter = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        let bind = rot_trans_to_mat4(quarter, [10.0, 0.0, 0.0]);
        let mut entry = IndexMap::new();
        entry.insert("Rotation".to_string(), rot_struct([0, 1, 2].map(|i| [bind[i][0], bind[i][1], bind[i][2]])));
        entry.insert("Translation".to_string(), vec_struct([bind[0][3], bind[1][3], bind[2][3]]));
        let mut data_fields = IndexMap::new();
        data_fields.insert("Bone List".to_string(), NifValue::Array(vec![NifValue::Struct(entry)]));
        let data = nif.add_block("BSSkin::BoneData", Some(data_fields));
        let mut inst_fields = IndexMap::new();
        inst_fields.insert("Data".to_string(), NifValue::Ref(data as i32));
        inst_fields.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(bone as i32)]));
        let skin = nif.add_block("BSSkin::Instance", Some(inst_fields));
        let mut vertex = IndexMap::new();
        vertex.insert("Vertex".to_string(), NifValue::Vec3([1.0, 0.0, 5.0]));
        vertex.insert("Normal".to_string(), NifValue::Vec3([1.0, 0.0, 0.0]));
        let mut shape_fields = IndexMap::new();
        shape_fields.insert("Skin".to_string(), NifValue::Ref(skin as i32));
        shape_fields.insert("Vertex Data".to_string(), NifValue::Array(vec![NifValue::Struct(vertex)]));
        let shape = nif.add_block("BSTriShape", Some(shape_fields));

        move_skin_space_to_model_space(&mut nif, false);

        let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else { panic!("vertex data") };
        let NifValue::Struct(vertex) = &vertices[0] else { panic!("vertex") };
        let close = |a: [f64; 3], b: [f64; 3]| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-5);
        assert!(close(read_translation(vertex.get("Vertex").unwrap()), [10.0, 1.0, 5.0]));
        assert!(close(read_translation(vertex.get("Normal").unwrap()), [0.0, 1.0, 0.0]));
        let bind = collect_bind_matrices_by_name(&nif)["Bip01 LPauldron"];
        assert!((0..3).all(|i| (0..4).all(|j| (bind[i][j] - f64::from(i == j)).abs() < 1e-5)), "world @ bind is identity: {bind:?}");
    }

    /// An FNV/FO3 shape weighted only to `Bip01 Head`, whose `Head` bone is the renamed `Bip01 Neck1` node 5.4
    /// under the head its bind was made for.
    #[test]
    fn legacy_head_only_skin_keeps_its_vertices_when_its_node_is_not_its_bind() {
        let mut nif = NifFile::new("fo4");
        let neck = add_bone(&mut nif, "Head", identity3(), [0.0, -1.02, 107.41], &[]);
        let mut entry = IndexMap::new();
        entry.insert("Rotation".to_string(), rot_struct(identity3()));
        entry.insert("Translation".to_string(), vec_struct([0.0, -0.29, -112.84]));
        let mut data_fields = IndexMap::new();
        data_fields.insert("Bone List".to_string(), NifValue::Array(vec![NifValue::Struct(entry)]));
        let data = nif.add_block("BSSkin::BoneData", Some(data_fields));
        let mut inst_fields = IndexMap::new();
        inst_fields.insert("Data".to_string(), NifValue::Ref(data as i32));
        inst_fields.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(neck as i32)]));
        let skin = nif.add_block("BSSkin::Instance", Some(inst_fields));
        let mut vertex = IndexMap::new();
        vertex.insert("Vertex".to_string(), NifValue::Vec3([1.0, 6.0, 118.0]));
        let mut shape_fields = IndexMap::new();
        shape_fields.insert("Skin".to_string(), NifValue::Ref(skin as i32));
        shape_fields.insert("Vertex Data".to_string(), NifValue::Array(vec![NifValue::Struct(vertex)]));
        let shape = nif.add_block("BSTriShape", Some(shape_fields));
        let position = |nif: &NifFile| {
            let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else { panic!("vertex data") };
            let NifValue::Struct(vertex) = &vertices[0] else { panic!("vertex") };
            read_translation(vertex.get("Vertex").unwrap())
        };

        let mut other_games = nif.clone();
        move_skin_space_to_model_space(&mut other_games, false);
        assert!((position(&other_games)[2] - 112.57).abs() < 1e-4, "a non-legacy skin moves by its node: {:?}", position(&other_games));

        move_skin_space_to_model_space(&mut nif, true);
        let close = |a: [f64; 3], b: [f64; 3]| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4);
        assert!(close(position(&nif), [1.0, 6.0, 118.0]), "the mask stays where its bind puts it: {:?}", position(&nif));
        let bind = collect_bind_matrices_by_name(&nif)["Head"];
        let world = rot_trans_to_mat4(identity3(), [0.0, -1.02, 107.41]);
        assert!(approx_identity(&mat4_mul(&world, &bind), 1e-5), "its bind follows the node");
        move_skin_space_to_model_space(&mut nif, false);
        assert!(close(position(&nif), [1.0, 6.0, 118.0]));
    }

    #[test]
    fn head_frame_skin_is_moved_into_model_space_before_the_rebind() {
        // Skyrim hair: vertices around the origin, bound to a head node at z=120 (FO4's sits at z=121).
        let mut nif = NifFile::new("fo4");
        let head = add_bone(&mut nif, "HEAD", identity3(), [0.0, -1.5, 120.0], &[]);
        nif.add_block("NiNode", None);
        let mut entry = IndexMap::new();
        entry.insert("Rotation".to_string(), rot_struct(identity3()));
        entry.insert("Translation".to_string(), vec_struct([0.0; 3]));
        let mut data_fields = IndexMap::new();
        data_fields.insert("Bone List".to_string(), NifValue::Array(vec![NifValue::Struct(entry)]));
        let data = nif.add_block("BSSkin::BoneData", Some(data_fields));
        let mut inst_fields = IndexMap::new();
        inst_fields.insert("Data".to_string(), NifValue::Ref(data as i32));
        inst_fields.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(head as i32)]));
        let skin = nif.add_block("BSSkin::Instance", Some(inst_fields));
        let mut vertex = IndexMap::new();
        vertex.insert("Vertex".to_string(), NifValue::Vec3([1.0, 2.0, 10.0]));
        let mut shape_fields = IndexMap::new();
        shape_fields.insert("Skin".to_string(), NifValue::Ref(skin as i32));
        shape_fields.insert("Translation".to_string(), vec_struct([0.0, -1.5, 120.0]));
        shape_fields.insert("Vertex Data".to_string(), NifValue::Array(vec![NifValue::Struct(vertex)]));
        let shape = nif.add_block("BSTriShape", Some(shape_fields));

        let mut skeleton = NifFile::new("fo4");
        add_bone(&mut skeleton, "HEAD", identity3(), [0.0, -1.0, 121.0], &[]);

        // convert_file moves the skin before its retarget; the rebind's own call must not move it twice.
        move_skin_space_to_model_space(&mut nif, false);
        let bind = collect_bind_matrices_by_name(&nif)["HEAD"];
        assert!((bind[2][3] + 120.0).abs() < 1e-5, "inverse(bind) names the head joint in model space");
        let report = rebind_skin_to_skeleton(&mut nif, &skeleton);

        assert_eq!(report.rebound, 1);
        let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else {
            panic!("vertex data");
        };
        let NifValue::Struct(vertex) = &vertices[0] else { panic!("vertex") };
        let position = read_translation(vertex.get("Vertex").unwrap());
        assert!((position[0] - 1.0).abs() < 1e-5 && (position[1] - 0.5).abs() < 1e-5 && (position[2] - 130.0).abs() < 1e-5);
        assert_eq!(read_translation(nif.blocks[shape].get_field("Translation").unwrap()), [0.0; 3]);
        // Rendered on the FO4 skeleton the vertex keeps its place relative to the head.
        let bind = collect_bind_matrices_by_name(&nif)["HEAD"];
        let world = rot_trans_to_mat4(identity3(), [0.0, -1.0, 121.0]);
        let skinned = mat4_mul(&world, &bind);
        assert!((skinned[2][3]).abs() < 1e-5, "world @ bind is identity after the rebind");
    }

    /// FaceGen hair weighted to `NPC Head` (identity bind) and `NPC Spine2`, whose FaceGen node sits 3.9 off its
    /// joint, so the bones never agree on one offset.
    #[test]
    fn head_frame_skin_moves_when_another_bone_node_is_off_its_bind() {
        let mut nif = NifFile::new("fo4");
        let head = add_bone(&mut nif, "Head", identity3(), [-0.000256, -1.547517, 120.34359], &[]);
        let spine = add_bone(&mut nif, "Chest_skin", identity3(), [0.000004, -5.93182, 91.24884], &[]);
        let entry = |translation: [f64; 3]| {
            let mut entry = IndexMap::new();
            entry.insert("Rotation".to_string(), rot_struct(identity3()));
            entry.insert("Translation".to_string(), vec_struct(translation));
            NifValue::Struct(entry)
        };
        let mut data_fields = IndexMap::new();
        data_fields.insert(
            "Bone List".to_string(),
            NifValue::Array(vec![entry([-0.000248, 0.457523, 29.41966]), entry([0.0; 3])]),
        );
        let data = nif.add_block("BSSkin::BoneData", Some(data_fields));
        let mut inst_fields = IndexMap::new();
        inst_fields.insert("Data".to_string(), NifValue::Ref(data as i32));
        inst_fields.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(spine as i32), NifValue::Ref(head as i32)]));
        let skin = nif.add_block("BSSkin::Instance", Some(inst_fields));
        let mut vertex = IndexMap::new();
        vertex.insert("Vertex".to_string(), NifValue::Vec3([4.328125, 5.847656, 7.300781]));
        let mut shape_fields = IndexMap::new();
        shape_fields.insert("Skin".to_string(), NifValue::Ref(skin as i32));
        shape_fields.insert("Vertex Data".to_string(), NifValue::Array(vec![NifValue::Struct(vertex)]));
        let shape = nif.add_block("BSTriShape", Some(shape_fields));

        move_skin_space_to_model_space(&mut nif, false);

        let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else { panic!("vertex data") };
        let NifValue::Struct(vertex) = &vertices[0] else { panic!("vertex") };
        let position = read_translation(vertex.get("Vertex").unwrap());
        let close = |a: [f64; 3], b: [f64; 3]| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4);
        assert!(close(position, [4.327869, 4.300139, 127.644371]), "the hair moves up to the head: {position:?}");
        let head_bind = collect_bind_matrices_by_name(&nif)["Head"];
        assert!((head_bind[2][3] + 120.34359).abs() < 1e-4, "inverse(bind) names the head joint in model space");
    }

    #[test]
    fn rebind_puts_bone_spheres_in_bone_space() {
        let mut nif = NifFile::new("fo4");
        let foot = add_bone(&mut nif, "LLeg_Foot", identity3(), [0.0; 3], &[]);
        let mut sphere = IndexMap::new();
        sphere.insert("Center".to_string(), NifValue::Vec3([0.0, 0.0, 12.0]));
        sphere.insert("Radius".to_string(), NifValue::Float(2.0));
        let mut entry = IndexMap::new();
        entry.insert("Bounding Sphere".to_string(), NifValue::Struct(sphere));
        entry.insert("Rotation".to_string(), rot_struct(identity3()));
        entry.insert("Translation".to_string(), vec_struct([0.0; 3]));
        let mut data_fields = IndexMap::new();
        data_fields.insert("Bone List".to_string(), NifValue::Array(vec![NifValue::Struct(entry)]));
        let data = nif.add_block("BSSkin::BoneData", Some(data_fields));
        let mut inst_fields = IndexMap::new();
        inst_fields.insert("Data".to_string(), NifValue::Ref(data as i32));
        inst_fields.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(foot as i32)]));
        let skin = nif.add_block("BSSkin::Instance", Some(inst_fields));
        let vertex = |z: f32| {
            let mut v = IndexMap::new();
            v.insert("Vertex".to_string(), NifValue::Vec3([0.0, 0.0, z]));
            v.insert("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0)]));
            v.insert("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(0)]));
            NifValue::Struct(v)
        };
        let mut shape_fields = IndexMap::new();
        shape_fields.insert("Skin".to_string(), NifValue::Ref(skin as i32));
        shape_fields.insert("Vertex Data".to_string(), NifValue::Array(vec![vertex(10.0), vertex(14.0)]));
        nif.add_block("BSTriShape", Some(shape_fields));
        let mut skeleton = NifFile::new("fo4");
        add_bone(&mut skeleton, "LLeg_Foot", identity3(), [0.0, 0.0, 9.0], &[]);

        assert_eq!(rebind_skin_to_skeleton(&mut nif, &skeleton).rebound, 1);

        let Some(NifValue::Array(list)) = nif.blocks[data].get_field("Bone List") else { panic!("bone list") };
        let NifValue::Struct(entry) = &list[0] else { panic!("entry") };
        let Some(NifValue::Struct(sphere)) = entry.get("Bounding Sphere") else { panic!("sphere") };
        // Model z 10..14 on a foot at z 9: bone-space centre z 3, not the model-space 12.
        assert_eq!(read_translation(&sphere["Center"]), [0.0, 0.0, 3.0]);
        assert_eq!(num(&sphere["Radius"]), Some(2.0));
    }
}
