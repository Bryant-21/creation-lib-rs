//! Legacy (FNV) weapon mods -> FO4 modular parts. FNV ships one complete mesh per mod combination; diffing a
//! single-mod variant against the base gives the mod's part (shapes it adds or changes) and the base's default part
//! for that slot (shapes it drops or changes). The base gains a `P-FNVMod<slot>` connect point, every part a
//! `C-FNVMod<slot>`. An OMOD is one mesh on one attach point, so a slot whose changes move with several nodes keeps
//! the group that changes most. Shapes match by name and nearest shared ancestor node.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::model::{NifFile, NifValue};
use crate::operations::access::ref_list;
use crate::operations::copy::{collect_dependency_tree, copy_blocks, forward_refs};
use crate::operations::nif_file_ext::Transform;
use crate::schema::SCHEMA;
use crate::weapon_attachment::{ParentConnectPoint, replace_parent_connect_points_with_prefix};

pub const POINT_PREFIX: &str = "P-FNVMod";
const BASIS: &str = "LegacyWeaponBasis";

pub fn parent_point(slot: u8) -> String {
    format!("{POINT_PREFIX}{slot}")
}

pub fn child_point(slot: u8) -> String {
    format!("C-FNVMod{slot}")
}

#[derive(Clone, Debug, Default)]
pub struct ModSplit {
    pub slot: u8,
    pub anchor: String,
    pub mod_part: Option<NifFile>,
    pub default_part: Option<NifFile>,
    pub removed: Vec<(String, String)>,
    /// Shapes the variant changes on other nodes, left as the base has them; the rebuild check skips them.
    pub left_as_base: Vec<String>,
    pub warnings: Vec<String>,
}

fn text(value: Option<&NifValue>) -> Option<&str> {
    match value? {
        NifValue::String(s) | NifValue::Char(s) => Some(s.trim_end_matches('\0')),
        _ => None,
    }
}

fn name(nif: &NifFile, id: usize) -> String {
    text(nif.blocks[id].get_field("Name")).unwrap_or_default().to_string()
}

fn root(nif: &NifFile) -> usize {
    nif.header.footer_roots.iter().find(|r| **r >= 0).map_or(0, |r| *r as usize)
}

fn is_shape(nif: &NifFile, id: usize) -> bool {
    nif.blocks[id].type_name.ends_with("TriShape")
}

/// A shape's vertices placed by `world`, on a 0.01 grid.
fn grid_points(nif: &NifFile, id: usize, world: &Transform) -> HashSet<[i64; 3]> {
    crate::operations::access::vertex_positions(&nif.blocks[id])
        .unwrap_or_default()
        .into_iter()
        .map(|v| world.apply(v.map(f64::from)).map(|c| (c * 100.0).round() as i64))
        .collect()
}

fn inverse(t: &Transform) -> Transform {
    let r = t.rotation;
    let rotation = [[r[0][0], r[1][0], r[2][0]], [r[0][1], r[1][1], r[2][1]], [r[0][2], r[1][2], r[2][2]]];
    let inv = Transform { rotation, translation: [0.0; 3], scale: 1.0 / t.scale };
    let moved = inv.apply(t.translation);
    Transform { translation: moved.map(|v| -v), ..inv }
}

struct Shape {
    id: usize,
    name: String,
    /// The direct parent's name (base shapes: how [`mount_mod_points`] finds them again).
    parent: String,
    anchor: String,
    animated: Option<String>,
    world: Transform,
    points: HashSet<[i64; 3]>,
    triangles: usize,
    skinned: bool,
}

/// The base's animated nodes (those with a controller), by name, with their world transforms.
fn animated_nodes(base: &NifFile) -> HashMap<String, Transform> {
    (0..base.blocks.len())
        .filter(|id| base.blocks[*id].type_name.contains("Node") && base.ref_index(*id, "Controller").is_some())
        .map(|id| (name(base, id), base.world_transform(id)))
        .collect()
}

/// Block `id` of `nif` in the base's space: under a node named like one of the base's `animated` ones, it is
/// placed by its offset from that node, set on the base's (rest poses differ between exports); else by `root_as`
/// and its world transform.
fn placed(nif: &NifFile, parents: &HashMap<usize, usize>, id: usize, animated: &HashMap<String, Transform>, root_as: &Transform) -> (Transform, Option<String>) {
    let mut node = parents.get(&id).copied();
    while let Some(at) = node {
        if let Some(rest) = animated.get(&name(nif, at)) {
            return (rest.compose(&inverse(&nif.world_transform(at)).compose(&nif.world_transform(id))), Some(name(nif, at)));
        }
        node = parents.get(&at).copied();
    }
    (root_as.compose(&nif.world_transform(id)), None)
}

/// Every shape of `nif`, anchored on its nearest ancestor that `known` accepts; `alias` renames nodes
/// and `root_as` places the root (the variant root as the base basis).
fn shapes(nif: &NifFile, known: &dyn Fn(&str) -> bool, alias: &HashMap<usize, String>, root_as: &Transform, animated: &HashMap<String, Transform>) -> Vec<Shape> {
    let parents = nif.parent_map();
    let node_name = |id: usize| alias.get(&id).cloned().unwrap_or_else(|| name(nif, id));
    (0..nif.blocks.len())
        .filter(|id| is_shape(nif, *id) && parents.contains_key(id))
        .map(|id| {
            let mut node = parents[&id];
            while !known(&node_name(node)) {
                let Some(&up) = parents.get(&node) else { break };
                node = up;
            }
            let skinned = nif.blocks[id].get_field("Skin").is_some_and(|skin| matches!(skin, NifValue::Ref(r) if *r >= 0));
            let (world, animated) = placed(nif, &parents, id, animated, root_as);
            Shape {
                id,
                name: name(nif, id),
                parent: node_name(parents[&id]),
                anchor: node_name(node),
                animated,
                points: grid_points(nif, id, &world),
                triangles: crate::operations::access::triangle_indices(&nif.blocks[id]).map_or(0, |t| t.len()),
                world,
                skinned,
            }
        })
        .collect()
}

fn node_id(nif: &NifFile, wanted: &str) -> Option<usize> {
    (0..nif.blocks.len()).find(|id| nif.blocks[*id].type_name.contains("Node") && name(nif, *id) == wanted)
}

/// The deepest base node that is `anchors`' own or an ancestor of each of them (the base root if none is).
fn common_ancestor<'a>(base: &NifFile, anchors: impl Iterator<Item = &'a str>) -> String {
    let parents = base.parent_map();
    let chain = |anchor: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut node = node_id(base, anchor);
        while let Some(id) = node {
            out.push(name(base, id));
            node = parents.get(&id).copied();
        }
        out
    };
    let mut anchors = anchors;
    let Some(first) = anchors.next() else { return String::new() };
    let mut common = chain(first);
    for anchor in anchors {
        let other = chain(anchor);
        common.retain(|node| other.contains(node));
    }
    common.into_iter().next().unwrap_or_else(|| name(base, root(base)))
}

fn set_transform(nif: &mut NifFile, id: usize, t: &Transform) {
    let block = &mut nif.blocks[id];
    block.set_field("Translation", NifValue::Vec3(t.translation.map(|v| v as f32)));
    block.set_field("Rotation", NifValue::Matrix33(t.rotation.map(|row| row.map(|v| v as f32))));
    block.set_field("Scale", NifValue::Float(t.scale));
}

/// A part NIF of `shapes` (from `source`), already relative to the slot anchor.
fn build_part(source: &NifFile, shapes: &[(usize, Transform)], root_name: &str, point: String) -> NifFile {
    let mut part = NifFile::new("fo4");
    part.blocks[0].type_name = "NiNode".into();
    part.blocks[0].set_field("Name", NifValue::String(root_name.into()));
    for (id, local) in shapes {
        let map = copy_blocks(source, &[*id], &mut part, Some(0));
        set_transform(&mut part, map[id], local);
    }
    let mut fields = IndexMap::new();
    fields.insert("Name".to_string(), NifValue::String("CPT".into()));
    fields.insert("Skinned".to_string(), NifValue::Bool(false));
    fields.insert("Num Points".to_string(), NifValue::UInt(1));
    fields.insert("Point Name".to_string(), NifValue::Array(vec![NifValue::String(point)]));
    let cpt = part.add_block("BSConnectPoint::Children", Some(fields));
    let mut extras = ref_list(part.blocks[0].get_field("Extra Data List"));
    extras.push(cpt as i32);
    part.blocks[0].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    part.blocks[0].set_field("Extra Data List", NifValue::Array(extras.into_iter().map(NifValue::Ref).collect()));
    part.header.footer_roots = vec![0];
    part.rebuild_header();
    part
}

pub fn split_mod(base: &NifFile, variant: &NifFile, slot: u8, part_name: &str) -> ModSplit {
    let mut split = ModSplit { slot, ..Default::default() };
    let base_nodes: HashSet<String> = (0..base.blocks.len()).filter(|id| base.blocks[*id].type_name.contains("Node")).map(|id| name(base, id)).collect();
    let mut alias = HashMap::new();
    let root_as = if base_nodes.contains(BASIS) && node_id(variant, BASIS).is_none() {
        alias.insert(root(variant), BASIS.to_string());
        node_id(base, BASIS).map_or(Transform::IDENTITY, |id| base.world_transform(id))
    } else {
        alias.insert(root(variant), name(base, root(base)));
        Transform::IDENTITY
    };
    let animated = animated_nodes(base);
    let base_shapes = shapes(base, &|_| true, &HashMap::new(), &Transform::IDENTITY, &animated);
    let variant_shapes = shapes(variant, &|n| base_nodes.contains(n), &alias, &root_as, &animated);
    // Identity is the geometry where it sits: re-exported variants rename shapes and move nodes. Vertex order, UVs and
    // signed zeros change on re-export; counted as changed, a rifle's bolt would leave its animated node for a static
    // part.
    let same = |a: &Shape, b: &Shape| {
        !a.points.is_empty() && a.triangles == b.triangles && covered(&a.points, &b.points) && covered(&b.points, &a.points)
    };
    let added: Vec<&Shape> = variant_shapes.iter().filter(|v| !base_shapes.iter().any(|b| same(b, v))).collect();
    let dropped: Vec<&Shape> = base_shapes.iter().filter(|b| !variant_shapes.iter().any(|v| same(b, v))).collect();
    for shape in added.iter().chain(&dropped).filter(|s| s.skinned) {
        split.warnings.push(format!("slot {slot}: skinned shape {} left out", shape.name));
    }
    let added: Vec<&Shape> = added.into_iter().filter(|s| !s.skinned).collect();
    let dropped: Vec<&Shape> = dropped.into_iter().filter(|s| !s.skinned).collect();
    if added.is_empty() && dropped.is_empty() {
        split.warnings.push(format!("slot {slot}: variant matches the base"));
        return split;
    }
    // Shapes move with their animated node (or the static frame). An OMOD is one mesh on one point: the slot keeps the
    // group that changes most, by the summed distance from each moved vertex to the other model. The others stay as
    // the base has them: re-expressed against an animated node a static shape would turn with it in game.
    let all_points = |shapes: &[Shape]| shapes.iter().flat_map(|s| s.points.iter().copied()).collect::<Vec<_>>();
    let (base_points, variant_points) = (all_points(&base_shapes), all_points(&variant_shapes));
    let (base_set, variant_set): (HashSet<_>, HashSet<_>) = (base_points.iter().copied().collect(), variant_points.iter().copied().collect());
    let distance = |p: &[i64; 3], to: &[[i64; 3]]| to.iter().map(|q| (0..3).map(|i| ((p[i] - q[i]) as f64).powi(2)).sum::<f64>()).fold(f64::MAX, f64::min).sqrt();
    let mut change: Vec<(Option<&str>, f64)> = Vec::new();
    for (shape, (set, points)) in added.iter().map(|s| (s, (&base_set, &base_points))).chain(dropped.iter().map(|s| (s, (&variant_set, &variant_points)))) {
        let new: f64 = shape.points.iter().filter(|p| !near(p, set)).map(|p| distance(p, points)).sum();
        match change.iter_mut().find(|(group, _)| *group == shape.animated.as_deref()) {
            Some((_, total)) => *total += new,
            None => change.push((shape.animated.as_deref(), new)),
        }
    }
    let group = change.iter().max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0))).and_then(|(group, _)| *group);    let (kept_added, kept_dropped): (Vec<&Shape>, Vec<&Shape>) =
        (added.iter().copied().filter(|s| s.animated.as_deref() == group).collect(), dropped.iter().copied().filter(|s| s.animated.as_deref() == group).collect());
    split.left_as_base = added.iter().chain(&dropped).filter(|s| s.animated.as_deref() != group).map(|s| s.name.clone()).collect();
    if !split.left_as_base.is_empty() {
        split.warnings.push(format!("slot {slot}: changes on other nodes left as the base has them: {:?}", split.left_as_base));
    }
    let anchor = group.map_or_else(|| common_ancestor(base, kept_added.iter().chain(&kept_dropped).map(|s| s.anchor.as_str())), str::to_string);
    let to_anchor = inverse(&node_id(base, &anchor).map_or(Transform::IDENTITY, |id| base.world_transform(id)));
    let part = |shapes: &[&Shape], source: &NifFile, root_name: String| {
        let rows: Vec<_> = shapes.iter().map(|s| (s.id, to_anchor.compose(&s.world))).collect();
        (!rows.is_empty()).then(|| build_part(source, &rows, &root_name, child_point(slot)))
    };
    split.mod_part = part(&kept_added, variant, part_name.to_string());
    split.default_part = part(&kept_dropped, base, format!("{part_name}Default"));
    split.removed = kept_dropped.iter().map(|s| (s.name.clone(), s.parent.clone())).collect();
    split.anchor = anchor;
    split
}

/// Strips the default-part shapes from a base weapon model (`World.nif` / `FirstPerson.nif`, which
/// keep the converted base's node names) and adds the slots' connect points. Returns the shapes removed.
pub fn mount_mod_points(target: &mut NifFile, splits: &[&ModSplit]) -> usize {
    let parents = target.parent_map();
    let mut doomed = Vec::new();
    for (shape, parent) in splits.iter().flat_map(|s| &s.removed) {
        let found = (0..target.blocks.len()).find(|id| {
            is_shape(target, *id) && name(target, *id) == *shape && parents.get(id).is_some_and(|p| name(target, *p) == *parent)
        });
        if let Some(id) = found {
            doomed.push((id, parents[&id]));
        }
    }
    for (id, parent) in &doomed {
        let block = &mut target.blocks[*parent];
        let children: Vec<i32> = ref_list(block.get_field("Children")).into_iter().filter(|c| *c != *id as i32).collect();
        block.set_field("Num Children", NifValue::UInt(children.len() as u64));
        block.set_field("Children", NifValue::Array(children.into_iter().map(NifValue::Ref).collect()));
    }
    // A shape's shader, texture set and data go with it unless something else still uses them.
    let ids: Vec<usize> = doomed.iter().map(|(id, _)| *id).collect();
    let tree: HashSet<usize> = collect_dependency_tree(target, &ids).into_iter().collect();
    let shared: HashSet<usize> = (0..target.blocks.len())
        .filter(|id| !tree.contains(id))
        .flat_map(|id| forward_refs(&target.blocks[id], &SCHEMA))
        .filter(|r| *r >= 0)
        .map(|r| r as usize)
        .collect();
    let remove: Vec<usize> = tree.into_iter().filter(|id| !shared.contains(id)).collect();
    target.remove_blocks(&remove);
    let points: Vec<ParentConnectPoint> = splits
        .iter()
        .filter(|s| s.mod_part.is_some() || s.default_part.is_some())
        .map(|s| ParentConnectPoint { parent: s.anchor.clone(), name: parent_point(s.slot), rotation: [1.0, 0.0, 0.0, 0.0], translation: [0.0; 3], scale: 1.0 })
        .collect();
    replace_parent_connect_points_with_prefix(target, POINT_PREFIX, &points);
    doomed.len()
}

/// Vertices of every shape at 0.01 units, placed in the base's space ([`placed`]); `root_as` places the file's
/// root. Shapes named in `skip` are left out.
fn world_vertices(nif: &NifFile, root_as: &Transform, animated: &HashMap<String, Transform>, skip: &HashSet<&str>) -> HashSet<[i64; 3]> {
    let parents = nif.parent_map();
    let mut out = HashSet::new();
    for id in (0..nif.blocks.len()).filter(|id| is_shape(nif, *id) && !skip.contains(name(nif, *id).as_str())) {
        out.extend(grid_points(nif, id, &placed(nif, &parents, id, animated, root_as).0));
    }
    out
}

/// Every point of `a` lies within 0.01 of one in `b` (rounding can straddle a boundary).
fn covered(a: &HashSet<[i64; 3]>, b: &HashSet<[i64; 3]>) -> bool {
    a.iter().all(|p| near(p, b))
}

fn near(p: &[i64; 3], b: &HashSet<[i64; 3]>) -> bool {
    (-1..=1).any(|x| (-1..=1).any(|y| (-1..=1).any(|z| b.contains(&[p[0] + x, p[1] + y, p[2] + z]))))
}

/// The base mounted for every split, with the parts for `mods` (other slots keep their default parts).
pub fn assemble(base: &NifFile, splits: &[ModSplit], mods: &[u8]) -> (NifFile, Vec<String>) {
    let mut stripped = base.clone();
    mount_mod_points(&mut stripped, &splits.iter().collect::<Vec<_>>());
    let parts: Vec<(String, NifFile)> = splits
        .iter()
        .filter_map(|s| if mods.contains(&s.slot) { s.mod_part.clone() } else { s.default_part.clone() }.map(|p| (format!("slot{}", s.slot), p)))
        .collect();
    crate::weapon_assembly::assemble_default_build(&stripped, &parts)
}

/// Self-check: the mounted base with the parts for `mods` has the same geometry as `source` (the base for no
/// mods, else that variant or combination mesh), animated nodes at the base's rest pose, apart from the shapes
/// those slots leave as the base has them.
pub fn rebuilds(base: &NifFile, splits: &[ModSplit], mods: &[u8], source: &NifFile) -> bool {
    let (built, left) = assemble(base, splits, mods);
    let root_as = if mods.is_empty() { None } else { node_id(base, BASIS).filter(|_| node_id(source, BASIS).is_none()).map(|id| base.world_transform(id)) };
    let animated = animated_nodes(base);
    let skip: HashSet<&str> = splits.iter().filter(|s| mods.contains(&s.slot)).flat_map(|s| s.left_as_base.iter().map(String::as_str)).collect();
    let got = world_vertices(&built, &Transform::IDENTITY, &animated, &skip);
    let want = world_vertices(source, &root_as.unwrap_or(Transform::IDENTITY), &animated, &skip);
    left.is_empty() && covered(&got, &want) && covered(&want, &got)
}

/// The splits that can be mounted together, each proven to rebuild its variant; the rest come back with the
/// reason. Two mods that change one base shape cannot be independent FO4 parts: the later slot is left without
/// meshes.
pub fn select_mountable(base: &NifFile, candidates: Vec<(ModSplit, NifFile)>) -> (Vec<ModSplit>, Vec<(u8, &'static str)>) {
    let mut rejected = Vec::new();
    let mut claimed: HashSet<(String, String)> = HashSet::new();
    let mut kept: Vec<(ModSplit, NifFile)> = Vec::new();
    for (split, variant) in candidates {
        if split.mod_part.is_none() {
            rejected.push((split.slot, "no_part"));
        } else if split.removed.iter().any(|shape| claimed.contains(shape)) {
            rejected.push((split.slot, "shares_base_shape"));
        } else {
            claimed.extend(split.removed.iter().cloned());
            kept.push((split, variant));
        }
    }
    loop {
        let splits: Vec<ModSplit> = kept.iter().map(|(split, _)| split.clone()).collect();
        let Some(failing) = kept.iter().position(|(split, variant)| !rebuilds(base, &splits, &[split.slot], variant)) else {
            return (splits, rejected);
        };
        rejected.push((kept.remove(failing).0.slot, "does_not_rebuild"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mesh(relative: &str) -> Option<NifFile> {
        let root = std::env::var_os("FNV_CONVERTED_MESHES").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../mods/FNV/data/meshes/fnv")));
        let path = root.join(relative);
        source_vfs::is_file(&path).then(|| NifFile::load(path).unwrap())
    }

    #[test]
    fn fnv_357_revolver_frame_part_does_not_hang_off_the_cylinder() {
        let Some(base) = mesh("weapons/1handpistol/357revolverShort.NIF") else { return };
        let variant = mesh("weapons/1handpistol/357revolver.NIF").unwrap();
        let split = split_mod(&base, &variant, 2, "Mod2");
        assert!(split.removed.contains(&("357Pistol:0".to_string(), BASIS.to_string())), "the frame moves to the default part");
        // Shells under the cylinder are in the slot too, so the anchor is the basis node, not `##357Cylinder`
        // (the frame would spin with it).
        assert_eq!(split.anchor, BASIS);
        assert!(!split.removed.iter().any(|(shape, _)| shape.starts_with("##ShellFull") || shape.starts_with("Shel")), "{:?}", split.removed);
        assert!(split.left_as_base.iter().any(|shape| shape == "##LoadingGate:0"), "{:?}", split.left_as_base);
        let splits = [split];
        assert!(rebuilds(&base, &splits, &[], &base));
        assert!(rebuilds(&base, &splits, &[2], &variant));
    }

    #[test]
    fn fnv_hunting_rifle_bolt_stays_on_its_animated_node() {
        let Some(base) = mesh("weapons/2handrifle/huntingrifle.nif") else { return };
        let variant = mesh("weapons/2handrifle/huntingrifleExtMag.nif").unwrap();
        let split = split_mod(&base, &variant, 1, "Mod1");
        assert!(!split.removed.iter().any(|(shape, _)| shape.starts_with("##HRBolt")), "bolt left the base: {:?}", split.removed);
        // The extended magazine is the slot, on its own animated node so the reload moves it; the receiver's mag well
        // stays the base's (one OMOD is one mesh on one point).
        assert_eq!(split.removed, [("##HRClip:0".to_string(), "##HRClip".to_string())]);
        assert_eq!(split.anchor, "##HRClip");
        assert_eq!(split.left_as_base, ["HuntingRifle:0", "HuntingRifle:0"]);
        let mut mounted = base.clone();
        mount_mod_points(&mut mounted, &[&split]);
        let points: Vec<_> = crate::weapon_assembly::parent_points(&mounted).into_iter().map(|(name, parent, _)| (name, parent)).collect();
        assert_eq!(points, [("P-FNVMod1".to_string(), "##HRClip".to_string())]);
        let splits = [split];
        assert!(rebuilds(&base, &splits, &[], &base));
        assert!(rebuilds(&base, &splits, &[1], &variant));
    }

    #[test]
    fn slot_anchor_is_the_deepest_node_every_shape_sits_under() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].type_name = "NiNode".into();
        nif.blocks[0].set_field("Name", NifValue::String("Weapon".into()));
        let node = |nif: &mut NifFile, name: &str, parent: usize| {
            let mut fields = IndexMap::new();
            fields.insert("Name".to_string(), NifValue::String(name.into()));
            let id = nif.add_block("NiNode", Some(fields));
            let mut children = ref_list(nif.blocks[parent].get_field("Children"));
            children.push(id as i32);
            nif.blocks[parent].set_field("Children", NifValue::Array(children.into_iter().map(NifValue::Ref).collect()));
            id
        };
        let basis = node(&mut nif, BASIS, 0);
        let cylinder = node(&mut nif, "##Cylinder", basis);
        node(&mut nif, "##ShellFull", cylinder);
        node(&mut nif, "##Gate", basis);
        nif.header.footer_roots = vec![0];
        assert_eq!(common_ancestor(&nif, ["##ShellFull", "##Cylinder"].into_iter()), "##Cylinder");
        assert_eq!(common_ancestor(&nif, ["##ShellFull", "##Cylinder", "##ShellFull"].into_iter()), "##Cylinder");
        assert_eq!(common_ancestor(&nif, ["##ShellFull", "##Gate", BASIS].into_iter()), BASIS);
        assert_eq!(common_ancestor(&nif, ["Missing"].into_iter()), "Weapon");
    }

}
