//! FO4's weight slider (thin / muscular / fat) has no `_0`/`_1` meshes: the race scales the body's `_skin` helper bones by
//! the NPC's weight (`HumanRaceBoneScalesMale{Thin,Muscular,Fat}.txt`, plus per-outfit ARMA `BSMP` deltas), and vanilla
//! outfits are weighted to those helpers like the body. A translated outfit is weighted to the plain FO4 bones only, so the
//! body swells through it. Each plain-bone weight is shared between that bone and its `_skin` helpers in the proportion the
//! nearest FO4 body vertices use.

use std::collections::HashMap;

use super::{BindMatrix, SkinReference, SkinnedShape, dot, length, parent_names, posed_vertices, skinned_shapes, sub, triangles, vertex_views, world_by_name};
use crate::model::{NifFile, NifValue};

/// Outfit vertices within this distance of the body take the body's helpers in full; the share fades
/// to nothing at `NO_TRANSFER` (loose coat tails, backpacks), which then only follow their bones.
const FULL_TRANSFER: f64 = 4.0;
const NO_TRANSFER: f64 = 12.0;
const NEIGHBOURS: usize = 4;
const SLOTS: usize = 4;

struct BodyPoint {
    position: [f64; 3],
    weights: Vec<(String, f64)>,
}

pub(super) struct WeightReference {
    body: Vec<BodyPoint>,
    seams: Option<SeamSurface>,
    display: HashMap<String, String>,
}

impl SkinReference {
    pub(crate) fn fit_weights<'a>(&self, nif: &mut NifFile, skeleton: &NifFile, body: &NifFile, seam_meshes: Option<impl Iterator<Item = &'a NifFile>>) -> (usize, usize) {
        let weights = self.weights.get_or_init(|| WeightReference {
            body: body_points(body, &self.worlds),
            seams: seam_meshes.map(|meshes| seam_surface(meshes, &self.worlds)),
            display: display_names(skeleton),
        });
        let morphed = transfer_body_points(nif, &weights.body, &self.parents, &weights.display);
        let seams = weights.seams.as_ref().map_or(0, |seams| adopt_weight_surface(nif, seams, &self.parents, &weights.display));
        (morphed, seams)
    }
}

fn body_points(body: &NifFile, worlds: &HashMap<String, BindMatrix>) -> Vec<BodyPoint> {
    let mut points = Vec::new();
    for shape in skinned_shapes(body) {
        let views = vertex_views(body, shape.shape);
        for (view, posed) in views.iter().zip(posed_vertices(body, &shape, worlds)) {
            let Some(position) = posed else { continue };
            points.push(BodyPoint { position, weights: view.bones.iter().map(|&(b, w)| (shape.bones[b].clone(), w)).collect() });
        }
    }
    points
}

/// The plain bone a `_skin` helper hangs under (`lbuttfat_skin` -> `pelvis_skin` -> `pelvis`).
fn owner(bone: &str, parents: &HashMap<String, String>) -> Option<String> {
    let mut current = bone.to_string();
    for _ in 0..16 {
        if !current.ends_with("_skin") {
            return (current != bone).then_some(current);
        }
        current = parents.get(&current)?.clone();
    }
    None
}

fn fade(distance: f64) -> f64 {
    ((NO_TRANSFER - distance) / (NO_TRANSFER - FULL_TRANSFER)).clamp(0.0, 1.0)
}

/// Inverse-distance blend of the nearest body vertices' weights, and the distance to the nearest one.
fn body_blend(p: [f64; 3], body: &[BodyPoint]) -> Option<(HashMap<&str, f64>, f64)> {
    let mut nearest: Vec<(f64, usize)> = Vec::with_capacity(NEIGHBOURS + 1);
    for (i, point) in body.iter().enumerate() {
        let d = length(sub(point.position, p));
        if nearest.len() < NEIGHBOURS || d < nearest[nearest.len() - 1].0 {
            let at = nearest.partition_point(|(other, _)| *other <= d);
            nearest.insert(at, (d, i));
            nearest.truncate(NEIGHBOURS);
        }
    }
    let closest = nearest.first()?.0;
    let mut blend: HashMap<&str, f64> = HashMap::new();
    let mut total = 0.0;
    for (d, i) in &nearest {
        let w = 1.0 / (d + 1e-3);
        total += w;
        for (bone, weight) in &body[*i].weights {
            *blend.entry(bone.as_str()).or_default() += weight * w;
        }
    }
    blend.values_mut().for_each(|w| *w /= total);
    Some((blend, closest))
}

fn morph_weights(weights: &[(String, f64)], blend: &HashMap<&str, f64>, share: f64, parents: &HashMap<String, String>) -> Vec<(String, f64)> {
    let mut out: HashMap<String, f64> = HashMap::new();
    for (bone, weight) in weights {
        let group: Vec<(&str, f64)> =
            blend.iter().filter(|(b, _)| **b == bone.as_str() || owner(b, parents).as_deref() == Some(bone.as_str())).map(|(b, w)| (*b, *w)).collect();
        let total: f64 = group.iter().map(|(_, w)| w).sum();
        if bone.ends_with("_skin") || total <= 1e-6 || share <= 0.0 {
            *out.entry(bone.clone()).or_default() += weight;
            continue;
        }
        *out.entry(bone.clone()).or_default() += weight * (1.0 - share);
        for (helper, w) in group {
            *out.entry(helper.to_string()).or_default() += weight * share * w / total;
        }
    }
    let mut out: Vec<(String, f64)> = out.into_iter().filter(|(_, w)| *w > 1e-4).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(SLOTS);
    let sum: f64 = out.iter().map(|(_, w)| w).sum();
    out.iter_mut().for_each(|(_, w)| *w /= sum);
    out
}

/// Appends `bone` to the shape's skin: a node of that name (reused or new), a `Bones` ref and a
/// BoneData entry copied from `like` (the rebind that follows writes the real bind).
fn add_bone(nif: &mut NifFile, shape: &mut SkinnedShape, bone: &str, display: &str, like: usize) -> usize {
    let skin = match nif.blocks[shape.shape].get_field("Skin") {
        Some(NifValue::Ref(id)) if *id >= 0 => *id as usize,
        _ => return like,
    };
    let data = super::bone_data_id(nif, shape.shape);
    let node = nif
        .blocks
        .iter()
        .position(|b| b.type_name == "NiNode" && matches!(b.get_field("Name"), Some(NifValue::String(n)) if n.trim_end_matches('\0').eq_ignore_ascii_case(bone)))
        .unwrap_or_else(|| {
            let mut fields = indexmap::IndexMap::new();
            fields.insert("Name".into(), NifValue::String(display.to_string()));
            fields.insert("Flags".into(), NifValue::UInt(14));
            fields.insert("Translation".into(), NifValue::Vec3([0.0; 3]));
            fields.insert("Rotation".into(), NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]));
            fields.insert("Scale".into(), NifValue::Float(1.0));
            fields.insert("Num Children".into(), NifValue::UInt(0));
            fields.insert("Children".into(), NifValue::Array(Vec::new()));
            let node = nif.add_block("NiNode", Some(fields));
            // BSSkin::Instance keeps raw bone pointers: a node no parent holds is freed after load and TESNPC::ScaleSkinBones then
            // reads it (a crash).
            let root = match nif.blocks[skin].get_field("Skeleton Root") {
                Some(NifValue::Ref(id)) if *id >= 0 => *id as usize,
                _ => 0,
            };
            if let Some(NifValue::Array(children)) = nif.blocks[root].fields.get_mut("Children") {
                children.push(NifValue::Ref(node as i32));
                let count = children.len() as u64;
                nif.blocks[root].set_field("Num Children", NifValue::UInt(count));
            }
            node
        });
    if let Some(NifValue::Array(bones)) = nif.blocks[skin].fields.get_mut("Bones") {
        bones.push(NifValue::Ref(node as i32));
        let count = bones.len() as u64;
        nif.blocks[skin].set_field("Num Bones", NifValue::UInt(count));
    }
    if let Some(data) = data
        && let Some(NifValue::Array(list)) = nif.blocks[data].fields.get_mut("Bone List")
        && let Some(entry) = list.get(like).cloned()
    {
        list.push(entry);
        let count = list.len() as u64;
        nif.blocks[data].set_field("Num Bones", NifValue::UInt(count));
    }
    shape.bones.push(bone.to_string());
    shape.bones.len() - 1
}

pub fn transfer_body_morph_weights(nif: &mut NifFile, skeleton: &NifFile, body: &NifFile) -> usize {
    transfer_body_points(nif, &body_points(body, &world_by_name(skeleton)), &parent_names(skeleton), &display_names(skeleton))
}

fn transfer_body_points(nif: &mut NifFile, body: &[BodyPoint], parents: &HashMap<String, String>, display: &HashMap<String, String>) -> usize {
    if body.is_empty() {
        return 0;
    }
    let mut changed = 0;
    for mut shape in skinned_shapes(nif) {
        let views = vertex_views(nif, shape.shape);
        let mut rewritten: Vec<Option<Vec<(String, f64)>>> = Vec::with_capacity(views.len());
        for view in &views {
            let weights: Vec<(String, f64)> = view.bones.iter().filter_map(|&(b, w)| Some((shape.bones.get(b)?.clone(), w))).collect();
            let morphed = body_blend(view.position, body).and_then(|(blend, distance)| {
                let new = morph_weights(&weights, &blend, fade(distance), parents);
                new.iter().any(|(b, _)| !weights.iter().any(|(old, _)| old == b)).then_some(new)
            });
            rewritten.push(morphed);
        }
        changed += write_weights(nif, &mut shape, &rewritten, parents, display);
    }
    changed
}

fn display_names(skeleton: &NifFile) -> HashMap<String, String> {
    skeleton
        .blocks
        .iter()
        .filter_map(|b| match b.get_field("Name") {
            Some(NifValue::String(n)) => Some((n.trim_end_matches('\0').to_ascii_lowercase(), n.trim_end_matches('\0').to_string())),
            _ => None,
        })
        .collect()
}

fn write_weights(
    nif: &mut NifFile,
    shape: &mut SkinnedShape,
    rewritten: &[Option<Vec<(String, f64)>>],
    parents: &HashMap<String, String>,
    display: &HashMap<String, String>,
) -> usize {
    let mut index: HashMap<String, usize> = shape.bones.iter().enumerate().map(|(i, b)| (b.clone(), i)).collect();
    for new in rewritten.iter().flatten() {
        for (bone, _) in new {
            if !index.contains_key(bone) {
                let like = owner(bone, parents).and_then(|o| index.get(&o).copied()).unwrap_or(0);
                let name = display.get(bone).cloned().unwrap_or_else(|| bone.clone());
                let at = add_bone(nif, shape, bone, &name, like);
                index.insert(bone.clone(), at);
            }
        }
    }
    let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { return 0 };
    let mut changed = 0;
    for (vertex, new) in vertices.iter_mut().zip(rewritten) {
        let (NifValue::Struct(fields), Some(new)) = (vertex, new) else { continue };
        let (Some(NifValue::Array(weights)), Some(NifValue::Array(indices))) = (fields.get("Bone Weights"), fields.get("Bone Indices")) else { continue };
        let like = |template: &NifValue, value: f64| match template {
            NifValue::UInt(_) => NifValue::UInt(value as u64),
            NifValue::Int(_) => NifValue::Int(value as i64),
            _ => NifValue::Float(value),
        };
        let (wt, it) = (weights[0].clone(), indices[0].clone());
        let slots = weights.len().max(SLOTS);
        let w: Vec<NifValue> = (0..slots).map(|i| like(&wt, new.get(i).map_or(0.0, |(_, w)| *w))).collect();
        let ix: Vec<NifValue> = (0..slots).map(|i| like(&it, new.get(i).map_or(0, |(b, _)| index[b]) as f64)).collect();
        fields.insert("Bone Weights".to_string(), NifValue::Array(w));
        fields.insert("Bone Indices".to_string(), NifValue::Array(ix));
        changed += 1;
    }
    changed
}

/// Gives vertices of `shapes` at one position one set of weights, the mean of theirs, and exactly that position. A sleeve's
/// forearm and upper arm weight the elbow ring differently (72/23 in one, 81/16 in the other), and fitted bone by bone the
/// seam came out 0.2 apart; even a rounding difference parts them, because every later step moves the vertices of one `node_key` together.
pub(super) fn weld_seam_weights(nif: &mut NifFile, shapes: &[SkinnedShape], parents: &HashMap<String, String>) -> usize {
    let named = |shape: &SkinnedShape, view: &super::VertexView| -> Vec<(String, f64)> {
        view.bones.iter().filter(|(_, w)| *w > 0.0).filter_map(|&(b, w)| Some((shape.bones.get(b)?.clone(), w))).collect()
    };
    let views: Vec<_> = shapes.iter().map(|s| vertex_views(nif, s.shape)).collect();
    let mut shared: HashMap<[i64; 3], ([f64; 3], Vec<Vec<(String, f64)>>)> = HashMap::new();
    for (shape, views) in shapes.iter().zip(&views) {
        for view in views {
            shared.entry(super::body_conform::node_key(view.position)).or_insert((view.position, Vec::new())).1.push(named(shape, view));
        }
    }
    let mut changed = 0;
    for (shape, views) in shapes.iter().zip(&views) {
        let rewritten: Vec<Option<Vec<(String, f64)>>> = views
            .iter()
            .map(|view| {
                let (_, all) = &shared[&super::body_conform::node_key(view.position)];
                let of = |weights: &[(String, f64)], bone: &str| weights.iter().filter(|(b, _)| b == bone).map(|(_, w)| w).sum::<f64>();
                if all.iter().all(|w| w.iter().chain(&all[0]).all(|(bone, _)| of(w, bone) == of(&all[0], bone))) {
                    return None;
                }
                let mut mean: HashMap<&str, f64> = HashMap::new();
                for (bone, w) in all.iter().flatten() {
                    *mean.entry(bone.as_str()).or_default() += w;
                }
                let mut mean: Vec<(String, f64)> = mean.into_iter().map(|(b, w)| (b.to_string(), w)).collect();
                mean.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                mean.truncate(SLOTS);
                let sum: f64 = mean.iter().map(|(_, w)| w).sum();
                mean.iter_mut().for_each(|(_, w)| *w /= sum);
                Some(mean)
            })
            .collect();
        changed += write_weights(nif, &mut shape.clone(), &rewritten, parents, &HashMap::new());
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for (vertex, view) in vertices.iter_mut().zip(views) {
            let (at, _) = shared[&super::body_conform::node_key(view.position)];
            if at != view.position
                && let NifValue::Struct(fields) = vertex
                && let Some(value) = fields.get_mut("Vertex")
            {
                super::set_point(value, at);
            }
        }
    }
    changed
}

/// Gives a vertex weighted unlike most of its neighbours their weights, where three quarters of its part share those. FO3's
/// chest radio hangs from the collarbone but for two corners that hang from the chest, and FO4's collarbone, 2.7 farther out,
/// leaves those behind as spikes. A strap from belt to thigh has two halves and no strays.
pub(super) fn settle_stray_weights(nif: &mut NifFile, shapes: &[SkinnedShape], parents: &HashMap<String, String>) -> usize {
    let mut changed = 0;
    for shape in shapes {
        let views = vertex_views(nif, shape.shape);
        let graph = super::body_conform::cloth_graph(nif, std::slice::from_ref(shape));
        let node: Vec<usize> = views.iter().map(|view| graph.node_of[&super::body_conform::node_key(view.position)]).collect();
        let mut weights: Vec<&[(usize, f64)]> = vec![&[]; graph.members.len()];
        views.iter().zip(&node).for_each(|(view, &n)| weights[n] = &view.bones);
        let alike = |a: usize, b: usize| {
            let shared = |&(bone, w): &(usize, f64)| w.min(weights[b].iter().filter(|(other, _)| *other == bone).map(|(_, w)| w).sum());
            weights[a].iter().map(shared).sum::<f64>() >= 0.5
        };
        let mut settled = vec![None; weights.len()];
        for part in super::body_conform::connected_parts(&graph.members) {
            for &n in &part {
                let near = &graph.members[n];
                let unlike: Vec<usize> = near.iter().copied().filter(|&m| !alike(n, m)).collect();
                if unlike.len() * 2 <= near.len() {
                    continue;
                }
                let usual = unlike.into_iter().max_by_key(|&m| near.iter().filter(|&&other| alike(m, other)).count());
                settled[n] = usual.filter(|&usual| part.iter().filter(|&&m| alike(usual, m)).count() * 4 >= part.len() * 3);
            }
        }
        if settled.iter().all(Option::is_none) {
            continue;
        }
        let named = |n: usize| weights[n].iter().filter_map(|&(bone, w)| Some((shape.bones.get(bone)?.clone(), w))).collect();
        let rewritten: Vec<Option<Vec<(String, f64)>>> = node.iter().map(|&n| settled[n].map(named)).collect();
        changed += write_weights(nif, &mut shape.clone(), &rewritten, parents, &HashMap::new());
    }
    changed
}

/// Outfit cloth this close to the FO4 neck or wrist takes the surface's weights in full, fading to
/// its own at `SEAM_NONE`.
const SEAM_FULL: f64 = 1.5;
const SEAM_NONE: f64 = 4.0;

fn is_seam_bone(bone: &str) -> bool {
    let plain = bone.strip_suffix("_skin").unwrap_or(bone);
    plain == "head" || plain.starts_with("neck") || plain.ends_with("forearm2") || plain.ends_with("forearm3")
}

/// Glove vertices take the FO4 hand's weights: a source glove leaves the base of each finger on the palm, while FO4 bends it
/// with the finger, so in a fist that strip stays behind. `None` for a bone of neither, else the finger's digit (`None` for the palm).
fn hand_digit(bone: &str) -> Option<Option<u8>> {
    let plain = bone.strip_suffix("_skin").unwrap_or(bone);
    if plain.ends_with("arm_hand") {
        Some(None)
    } else {
        super::is_finger(plain).then(|| plain.as_bytes().get(plain.len() - 2).copied())
    }
}

/// The digit of the finger, or `Some(None)` for the palm, carrying most of `weights`.
fn dominant_digit<'a>(weights: impl Iterator<Item = (&'a str, f64)>) -> Option<Option<u8>> {
    weights.max_by(|a, b| a.1.total_cmp(&b.1)).and_then(|(bone, _)| hand_digit(bone))
}

pub(super) fn barycentric(q: [f64; 3], t: &[[f64; 3]; 3]) -> [f64; 3] {
    let (v0, v1, v2) = (sub(t[1], t[0]), sub(t[2], t[0]), sub(q, t[0]));
    let (d00, d01, d11, d20, d21) = (dot(v0, v0), dot(v0, v1), dot(v1, v1), dot(v2, v0), dot(v2, v1));
    let denom = d00 * d11 - d01 * d01;
    if denom.abs() < 1e-12 {
        return [1.0, 0.0, 0.0];
    }
    let v = (d11 * d20 - d01 * d21) / denom;
    let w = (d00 * d21 - d01 * d20) / denom;
    [1.0 - v - w, v, w]
}

/// The collar band follows the FO4 neck (head and head rear ride `Neck_skin`, `Neck1_skin`, `Head_skin`; the body seam
/// blends those into the chest), but a translated collar only has plain neck/spine bones, so a head turn parts them.
/// Cuffs part the same way: source sleeves and gloves twist the wrist on `ForeArm2`, FO4 hands and forearms on `ForeArm3` and `Hand`.
/// Outfit vertices near those surfaces of `meshes` take the surface's weights at the closest point, blended back to theirs over `SEAM_NONE`.
pub fn adopt_seam_weights(nif: &mut NifFile, skeleton: &NifFile, meshes: &[&NifFile]) -> usize {
    let surface = seam_surface(meshes.iter().copied(), &world_by_name(skeleton));
    adopt_weight_surface(nif, &surface, &parent_names(skeleton), &display_names(skeleton))
}

struct SeamSurface {
    triangles: Vec<([[f64; 3]; 3], [Vec<(String, f64)>; 3])>,
    /// `hand_digit` of each hand triangle's heaviest bone; only gloves adopt those, never from another finger.
    digits: Vec<Option<Option<u8>>>,
    grid: super::body_conform::TriangleGrid,
    all: Vec<u32>,
}

fn seam_surface<'a>(meshes: impl Iterator<Item = &'a NifFile>, worlds: &HashMap<String, BindMatrix>) -> SeamSurface {
    let mut surface = Vec::new();
    let mut digits = Vec::new();
    for mesh in meshes {
        for shape in skinned_shapes(mesh) {
            let views = vertex_views(mesh, shape.shape);
            let posed = posed_vertices(mesh, &shape, worlds);
            let weights_of = |v: usize| -> Vec<(String, f64)> { views[v].bones.iter().filter_map(|&(b, w)| Some((shape.bones.get(b)?.clone(), w))).collect() };
            // Most triangles touch no seam bone; only those that do pay for the bone-name copies.
            let seam_bones: Vec<bool> = shape.bones.iter().map(|bone| is_seam_bone(bone) || hand_digit(bone).is_some()).collect();
            let on_seam: Vec<bool> = views.iter().map(|view| view.bones.iter().any(|&(b, w)| w > 0.0 && seam_bones.get(b).copied().unwrap_or(false))).collect();
            for t in triangles(&mesh.blocks[shape.shape]) {
                let (Some(Some(a)), Some(Some(b)), Some(Some(c))) = (posed.get(t[0]), posed.get(t[1]), posed.get(t[2])) else { continue };
                if t.iter().any(|&v| on_seam[v]) {
                    let weights = t.map(weights_of);
                    let wrist = weights.iter().flatten().any(|(bone, _)| is_seam_bone(bone));
                    let mut total: HashMap<&str, f64> = HashMap::new();
                    for (bone, w) in weights.iter().flatten() {
                        *total.entry(bone.as_str()).or_default() += w;
                    }
                    digits.push(if wrist { None } else { dominant_digit(total.into_iter()) });
                    surface.push(([*a, *b, *c], weights));
                }
            }
        }
    }
    // Only a surface closer than SEAM_NONE takes a share, so the nearest one is searched among those.
    let grid = super::body_conform::TriangleGrid::new(surface.iter().map(|(tri, _)| tri), SEAM_NONE);
    let all = (0..surface.len() as u32).collect();
    SeamSurface { triangles: surface, digits, grid, all }
}

fn adopt_weight_surface(nif: &mut NifFile, seam: &SeamSurface, parents: &HashMap<String, String>, display: &HashMap<String, String>) -> usize {
    let SeamSurface { triangles: surface, digits, grid, all } = seam;
    if surface.is_empty() {
        return 0;
    }
    let mut scratch = Vec::new();
    let mut changed = 0;
    for mut shape in skinned_shapes(nif) {
        let views = vertex_views(nif, shape.shape);
        let rewritten: Vec<Option<Vec<(String, f64)>>> = views
            .iter()
            .map(|view| {
                let candidates = grid.candidates(view.position, &mut scratch).unwrap_or(all);
                let names = || view.bones.iter().filter_map(|&(b, w)| Some((shape.bones.get(b)?.as_str(), w)));
                let on_hand = names().any(|(bone, w)| w > 0.0 && hand_digit(bone).is_some());
                let own = dominant_digit(names()).flatten();
                let (distance, tri, q) = candidates
                    .iter()
                    .filter(|&&i| match digits[i as usize] {
                        None => true,
                        Some(digit) => on_hand && (own.is_none() || digit.is_none() || digit == own),
                    })
                    .map(|&i| {
                        let (q, _) = super::body_conform::closest_on_triangle(view.position, &surface[i as usize].0);
                        (length(sub(q, view.position)), i as usize, q)
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))?;
                let share = ((SEAM_NONE - distance) / (SEAM_NONE - SEAM_FULL)).clamp(0.0, 1.0);
                if share <= 0.0 {
                    return None;
                }
                let (corners, weights) = &surface[tri];
                let mut blend: HashMap<String, f64> = HashMap::new();
                for (k, bary) in barycentric(q, corners).into_iter().enumerate() {
                    for (bone, w) in &weights[k] {
                        *blend.entry(bone.clone()).or_default() += share * bary.max(0.0) * w;
                    }
                }
                for &(b, w) in &view.bones {
                    *blend.entry(shape.bones.get(b)?.clone()).or_default() += (1.0 - share) * w;
                }
                let mut out: Vec<(String, f64)> = blend.into_iter().filter(|(_, w)| *w > 1e-4).collect();
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                out.truncate(SLOTS);
                let sum: f64 = out.iter().map(|(_, w)| w).sum();
                (sum > 0.0).then(|| out.into_iter().map(|(b, w)| (b, w / sum)).collect())
            })
            .collect();
        changed += write_weights(nif, &mut shape, &rewritten, parents, display);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parents() -> HashMap<String, String> {
        HashMap::from([
            ("larm_forearm1_skin".to_string(), "larm_forearm1".to_string()),
            ("larm_upperfat_skin".to_string(), "larm_upperarm_skin".to_string()),
            ("larm_upperarm_skin".to_string(), "larm_upperarm".to_string()),
            ("larm_forearm1".to_string(), "larm_upperarm".to_string()),
        ])
    }

    #[test]
    fn two_shapes_weight_their_shared_seam_alike() {
        let mut nif = NifFile::new("fo4");
        let mut shape = |bones: [&str; 2], vertices: &[([f32; 3], [f64; 2])]| {
            let id = nif.add_block("BSSubIndexTriShape", None);
            let vertices = vertices
                .iter()
                .map(|(p, w)| {
                    NifValue::Struct(indexmap::IndexMap::from([
                        ("Vertex".to_string(), NifValue::Vec3(*p)),
                        ("Bone Weights".to_string(), NifValue::Array(w.map(NifValue::Float).to_vec())),
                        ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)])),
                    ]))
                })
                .collect();
            nif.blocks[id].set_field("Vertex Data", NifValue::Array(vertices));
            SkinnedShape { shape: id, bones: bones.map(str::to_string).to_vec() }
        };
        let forearm = shape(["larm_forearm1", "larm_upperarm"], &[([30.0, 1.0, 2.0], [0.7, 0.3]), ([35.0, 1.0, 2.0], [0.6, 0.4])]);
        let upper_arm = shape(["larm_upperarm", "larm_forearm1"], &[([30.00001, 1.0, 2.0], [0.1, 0.9])]);

        assert_eq!(weld_seam_weights(&mut nif, &[forearm.clone(), upper_arm.clone()], &parents()), 2);

        let weight = |shape: &SkinnedShape, vertex: usize, bone: &str| -> f64 {
            vertex_views(&nif, shape.shape)[vertex].bones.iter().filter(|(b, _)| shape.bones[*b] == bone).map(|(_, w)| w).sum()
        };
        for (shape, vertex, want) in [(&forearm, 0, 0.8), (&upper_arm, 0, 0.8), (&forearm, 1, 0.6)] {
            assert!((weight(shape, vertex, "larm_forearm1") - want).abs() < 1e-6);
            assert!((weight(shape, vertex, "larm_upperarm") - (1.0 - want)).abs() < 1e-6);
        }
        assert_eq!(vertex_views(&nif, forearm.shape)[0].position, vertex_views(&nif, upper_arm.shape)[0].position);
    }

    #[test]
    fn a_stray_corner_takes_its_parts_weights_and_a_strap_keeps_both_ends() {
        // Two strips of 2 x 8 vertices: one all on the collarbone but its first corner, one half collarbone and half chest.
        let mut nif = NifFile::new("fo4");
        let mut strip = |on_chest: &dyn Fn(usize) -> bool| {
            let vertex = |v: usize| {
                let bone = u64::from(on_chest(v));
                NifValue::Struct(indexmap::IndexMap::from([
                    ("Vertex".to_string(), NifValue::Vec3([(v / 2) as f32, (v % 2) as f32, 0.0])),
                    ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0)])),
                    ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(bone), NifValue::UInt(0)])),
                ]))
            };
            let tri = |t: [usize; 3]| NifValue::Struct(["v1", "v2", "v3"].into_iter().zip(t).map(|(k, v)| (k.to_string(), NifValue::UInt(v as u64))).collect());
            let id = nif.add_block("BSTriShape", None);
            nif.blocks[id].set_field("Vertex Data", NifValue::Array((0..16).map(vertex).collect()));
            nif.blocks[id].set_field("Triangles", NifValue::Array((0..14).map(|v| tri([v, v + 1, v + 2])).collect()));
            SkinnedShape { shape: id, bones: vec!["larm_collarbone".into(), "chest".into()] }
        };
        let radio = strip(&|v| v == 0);
        let strap = strip(&|v| v < 8);
        assert_eq!(settle_stray_weights(&mut nif, &[radio.clone(), strap.clone()], &parents()), 1);
        assert_eq!(vertex_views(&nif, radio.shape)[0].bones, [(0, 1.0)]);
        assert!((0..16).all(|v| vertex_views(&nif, strap.shape)[v].bones == [(usize::from(v < 8), 1.0)]));
    }

    #[test]
    fn added_helper_nodes_hang_under_the_skeleton_root() {
        let mut nif = NifFile::new("fo4");
        let mut root = indexmap::IndexMap::new();
        root.insert("Name".into(), NifValue::String("Scene Root".into()));
        root.insert("Children".into(), NifValue::Array(Vec::new()));
        let root = nif.add_block("NiNode", Some(root));
        let mut skin = indexmap::IndexMap::new();
        skin.insert("Skeleton Root".into(), NifValue::Ref(root as i32));
        skin.insert("Bones".into(), NifValue::Array(Vec::new()));
        let skin = nif.add_block("BSSkin::Instance", Some(skin));
        let mut shape = indexmap::IndexMap::new();
        shape.insert("Skin".into(), NifValue::Ref(skin as i32));
        let shape = nif.add_block("BSTriShape", Some(shape));
        let mut skinned = SkinnedShape { shape, bones: Vec::new() };

        add_bone(&mut nif, &mut skinned, "chest_skin", "Chest_skin", 0);

        let Some(NifValue::Array(children)) = nif.blocks[root].get_field("Children") else { panic!("children") };
        let Some(NifValue::Array(bones)) = nif.blocks[skin].get_field("Bones") else { panic!("bones") };
        assert_eq!(children, bones);
    }

    #[test]
    fn plain_weight_is_shared_with_the_body_helpers_in_body_proportion() {
        let blend: HashMap<&str, f64> =
            HashMap::from([("larm_upperarm_skin", 0.5), ("larm_upperfat_skin", 0.3), ("larm_forearm1_skin", 0.2)]);
        let weights = vec![("larm_upperarm".to_string(), 0.6), ("larm_forearm1".to_string(), 0.4)];
        let new: HashMap<String, f64> = morph_weights(&weights, &blend, 1.0, &parents()).into_iter().collect();
        // Upper arm 0.6 goes 5:3 to its two helpers, forearm 0.4 to its one; four slots, sum 1.
        assert!((new["larm_upperarm_skin"] - 0.375).abs() < 1e-9, "{new:?}");
        assert!((new["larm_upperfat_skin"] - 0.225).abs() < 1e-9, "{new:?}");
        assert!((new["larm_forearm1_skin"] - 0.4).abs() < 1e-9, "{new:?}");
        assert_eq!(new.len(), 3);
    }

    #[test]
    fn far_vertices_and_bones_the_body_lacks_keep_their_weights() {
        let blend: HashMap<&str, f64> = HashMap::from([("larm_forearm1_skin", 1.0)]);
        let weights = vec![("larm_upperarm".to_string(), 1.0)];
        assert_eq!(morph_weights(&weights, &blend, 1.0, &parents()), weights);
        let weights = vec![("larm_forearm1".to_string(), 1.0)];
        assert_eq!(morph_weights(&weights, &blend, 0.0, &parents()), weights);
        let half: HashMap<String, f64> = morph_weights(&weights, &blend, fade(8.0), &parents()).into_iter().collect();
        assert!((half["larm_forearm1"] - 0.5).abs() < 1e-9 && (half["larm_forearm1_skin"] - 0.5).abs() < 1e-9, "{half:?}");
    }
}
