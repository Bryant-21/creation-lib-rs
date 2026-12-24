//! FNV/FO3 power armor onto the FO4 power armor frame.
//! A legacy suit is one outfit on the human skeleton; FO4 power armor is six pieces skinned to the power armor skeleton
//! (hips 26 units higher, shins 1.8x and forearms 1.5x longer) around a frame about twice the girth of a human limb.
//! The torso and head follow the trunk, every segment takes a vanilla piece's cross-section, and each output keeps one piece.

use std::collections::HashMap;

use super::{BoneFit, add, cross, dot, length, point, posed_body_core_weights, rotation_between, scale, set_point, skinned_shapes, sub, translation, vertex_views, world_by_name};
use crate::model::{NifFile, NifValue};
use crate::skeleton_repose::BindMatrix;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerArmorPiece {
    Torso,
    LeftArm,
    RightArm,
    LeftLeg,
    RightLeg,
    Helmet,
}

impl PowerArmorPiece {
    pub const BODY: [Self; 5] = [Self::Torso, Self::LeftArm, Self::RightArm, Self::LeftLeg, Self::RightLeg];

    pub fn name(self) -> &'static str {
        match self {
            Self::Torso => "torso",
            Self::LeftArm => "larm",
            Self::RightArm => "rarm",
            Self::LeftLeg => "lleg",
            Self::RightLeg => "rleg",
            Self::Helmet => "helmet",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Torso, Self::LeftArm, Self::RightArm, Self::LeftLeg, Self::RightLeg, Self::Helmet].into_iter().find(|piece| piece.name().eq_ignore_ascii_case(name))
    }
}

/// No legacy vertex is clavicle-dominant, so the collarbone goes with its arm, as FO4's pauldrons do.
pub fn piece_of_bone(bone: &str) -> PowerArmorPiece {
    let bone = bone.to_ascii_lowercase();
    match () {
        _ if bone.starts_with("larm_") || bone.starts_with("l_pauldron") => PowerArmorPiece::LeftArm,
        _ if bone.starts_with("rarm_") || bone.starts_with("r_pauldron") => PowerArmorPiece::RightArm,
        _ if bone.starts_with("lleg_") => PowerArmorPiece::LeftLeg,
        _ if bone.starts_with("rleg_") => PowerArmorPiece::RightLeg,
        _ => PowerArmorPiece::Torso,
    }
}

/// FNV and FO3 share `characters/_male/skeleton.nif`: its pelvis, neck and head rest joints.
const LEGACY_PELVIS: [f64; 3] = [0.0, 0.6572, 67.7709];
const LEGACY_NECK: [f64; 3] = [0.0, -0.9118, 106.7736];
const LEGACY_HEAD: [f64; 3] = [0.0, 0.402, 112.8157];

/// Legacy collarbone rest joints. The left arm's extra Pip-Boy shapes outvote the clavicle bind with the pauldron's
/// (`Bip01 LPauldron` translates onto the collarbone too), which would point that segment back and turn the pauldron into a wing.
const LEGACY_COLLARBONES: [(&str, [f64; 3]); 2] = [("larm_collarbone", [-3.0186, -0.9125, 105.2321]), ("rarm_collarbone", [3.0186, -0.9125, 105.2321])];

pub(super) fn pin_legacy_collarbones(source: &mut HashMap<String, [f64; 3]>) {
    source.extend(LEGACY_COLLARBONES.map(|(bone, joint)| (bone.to_string(), joint)));
}

pub(super) const TRUNK_FIT: &str = "power_armor:trunk";
pub(super) const HEAD_FIT: &str = "power_armor:head";

/// The torso rides the pelvis -> neck segment and the head the head joint. Taken from the legacy rest skeleton, not the mesh
/// binds: a helmet has no pelvis, and `Bip01 Neck1` and `Bip01 Head` both translate to FO4's `Head`.
pub(super) fn add_trunk_and_head_fits(fits: &mut HashMap<String, BoneFit>, target: &HashMap<String, BindMatrix>) {
    let joint = |name: &str| target.get(name).map(translation);
    if let (Some(pelvis), Some(neck)) = (joint("pelvis"), joint("neck")) {
        let (from, to) = (sub(LEGACY_NECK, LEGACY_PELVIS), sub(neck, pelvis));
        let (from_len, to_len) = (length(from), length(to));
        let (from, to) = (scale(from, 1.0 / from_len), scale(to, 1.0 / to_len));
        fits.insert(TRUNK_FIT.into(), BoneFit { source_joint: LEGACY_PELVIS, target_joint: pelvis, segment: Some((from, to, rotation_between(from, to), to_len / from_len)) });
    }
    if let Some(head) = joint("head") {
        fits.insert(HEAD_FIT.into(), BoneFit { source_joint: LEGACY_HEAD, target_joint: head, segment: None });
    }
}

/// Boots stay level: the frame's toe joint sits on the ground under the ankle (39 degrees down), and a legacy foot -> toe
/// of about its length would be taken for the same joint and pitch the boot toe-down.
pub(super) fn keep_feet_level(fits: &mut HashMap<String, BoneFit>) {
    for foot in ["lleg_foot", "rleg_foot"] {
        if let Some(fit) = fits.get_mut(foot) {
            super::rigid_foot(fit);
        }
    }
}

pub(super) fn fit_for(major: Option<&str>, fits: &HashMap<String, BoneFit>) -> Option<BoneFit> {
    match major {
        None | Some("neck" | "neck1") => fits.get(TRUNK_FIT),
        Some("head") => fits.get(HEAD_FIT),
        Some(major) => fits.get(major),
    }
    .copied()
}

/// Bounds of a segment's scale, so a far-reaching reference (a strut, a backpack) cannot blow the piece up.
const MIN_SCALE: f64 = 0.8;
const MAX_SCALE: f64 = 2.2;

/// Segments a piece is widened about: start joint, end joint. Hands keep the frame's own.
const ENVELOPE_SEGMENTS: &[(&str, &str)] = &[
    ("pelvis", "neck"),
    ("larm_collarbone", "larm_upperarm"),
    ("larm_upperarm", "larm_forearm1"),
    ("larm_forearm1", "larm_hand"),
    ("rarm_collarbone", "rarm_upperarm"),
    ("rarm_upperarm", "rarm_forearm1"),
    ("rarm_forearm1", "rarm_hand"),
    ("lleg_thigh", "lleg_calf"),
    ("lleg_calf", "lleg_foot"),
    ("lleg_foot", "lleg_toe1"),
    ("rleg_thigh", "rleg_calf"),
    ("rleg_calf", "rleg_foot"),
    ("rleg_foot", "rleg_toe1"),
];

fn is_foot(segment: usize) -> bool {
    ENVELOPE_SEGMENTS.get(segment).is_some_and(|(start, _)| start.ends_with("_foot"))
}

/// `None` for hands, fingers and the head.
fn envelope_segment(bone: &str) -> Option<usize> {
    let bone = bone.to_ascii_lowercase();
    if ["hand", "finger", "head", "face", "helmet"].iter().any(|part| bone.contains(part)) {
        return None;
    }
    let side = if bone.starts_with("larm") || bone.starts_with("lleg") || bone.starts_with("l_") {
        "l"
    } else if bone.starts_with("rarm") || bone.starts_with("rleg") || bone.starts_with("r_") {
        "r"
    } else {
        return Some(0);
    };
    let start = if bone.contains("collarbone") || bone.contains("pauldron") {
        "arm_collarbone"
    } else if ["upperarm", "uppertwist", "shoulderfat", "upperfat"].iter().any(|part| bone.contains(part)) {
        "arm_upperarm"
    } else if bone.contains("forearm") {
        "arm_forearm1"
    } else if bone.contains("thigh") {
        "leg_thigh"
    } else if bone.contains("calf") {
        "leg_calf"
    } else if bone.contains("foot") || bone.contains("toe") {
        "leg_foot"
    } else {
        return Some(0);
    };
    let start = format!("{side}{start}");
    ENVELOPE_SEGMENTS.iter().position(|(name, _)| *name == start)
}

#[derive(Debug, Clone, Copy)]
struct Axis {
    start: [f64; 3],
    dir: [f64; 3],
    len: f64,
    e1: [f64; 3],
    e2: [f64; 3],
}

impl Axis {
    fn new(start: [f64; 3], end: [f64; 3]) -> Option<Self> {
        let v = sub(end, start);
        let len = length(v);
        if len < 1e-3 {
            return None;
        }
        let dir = scale(v, 1.0 / len);
        // Cross axes square to forward (+Y), so width and depth are measured apart, unless the segment runs along it.
        let reference = if dot(dir, [0.0, 1.0, 0.0]).abs() < 0.9 { [0.0, 1.0, 0.0] } else { [0.0, 0.0, 1.0] };
        let e1 = cross(dir, reference);
        let e1 = scale(e1, 1.0 / length(e1));
        Some(Self { start, dir, len, e1, e2: cross(dir, e1) })
    }

    fn locate(&self, p: [f64; 3]) -> (f64, [f64; 2]) {
        let local = sub(p, self.start);
        (dot(local, self.dir) / self.len, [dot(local, self.e1), dot(local, self.e2)])
    }

    fn stretch(&self, v: [f64; 3], k: [f64; 2]) -> [f64; 3] {
        add(add(v, scale(self.e1, (k[0] - 1.0) * dot(v, self.e1))), scale(self.e2, (k[1] - 1.0) * dot(v, self.e2)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Extent {
    lo: [f64; 2],
    hi: [f64; 2],
}

fn grow(extent: &mut Option<Extent>, c: [f64; 2]) {
    let e = extent.get_or_insert(Extent { lo: c, hi: c });
    for i in 0..2 {
        e.lo[i] = e.lo[i].min(c[i]);
        e.hi[i] = e.hi[i].max(c[i]);
    }
}

/// A segment's map of the cross-section: `c -> offset + scale * c`, one scale for width and depth.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SegmentMap {
    scale: f64,
    offset: [f64; 2],
}

const IDENTITY: SegmentMap = SegmentMap { scale: 1.0, offset: [0.0, 0.0] };

impl SegmentMap {
    fn apply(&self, axis: &Axis, p: [f64; 3]) -> [f64; 3] {
        let (_, c) = axis.locate(p);
        let shift = [0, 1].map(|i| self.offset[i] + (self.scale - 1.0) * c[i]);
        add(add(p, scale(axis.e1, shift[0])), scale(axis.e2, shift[1]))
    }
}

/// A segment's axis; a boot's runs straight down from the ankle to the toe joint's height, so its scale moves it level
/// and the sole stays flat. The ankle -> toe slope would tip the toe up.
fn segment_axis(segment: usize, start: [f64; 3], end: [f64; 3]) -> Option<Axis> {
    let end = if is_foot(segment) { [start[0], start[1], end[2]] } else { end };
    Axis::new(start, end)
}

/// The map taking the legacy piece's cross-section box onto the reference's, centre onto centre, with one scale for the
/// whole segment (the square root of the box areas' ratio), so the plates do not take the reference's own bumps. The scale stays under `cap`.
fn segment_map(reference: Option<Extent>, armor: Option<Extent>, cap: f64) -> SegmentMap {
    let (Some(r), Some(a)) = (reference, armor) else { return IDENTITY };
    let area = |e: Extent| (e.hi[0] - e.lo[0]) * (e.hi[1] - e.lo[1]);
    if area(a) < 1e-3 {
        return IDENTITY;
    }
    let k = (area(r) / area(a)).sqrt().clamp(MIN_SCALE, MAX_SCALE).min(cap);
    let centre = |e: Extent, i: usize| (e.lo[i] + e.hi[i]) / 2.0;
    SegmentMap { scale: k, offset: [0, 1].map(|i| centre(r, i) - k * centre(a, i)) }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct EnvelopeReport {
    pub vertices: usize,
    pub max_scale: f64,
    pub min_scale: f64,
    pub covered: usize,
}

fn dominant<'a>(weights: impl Iterator<Item = (&'a str, f64)>) -> Option<&'a str> {
    weights.fold(None::<(&str, f64)>, |best, (bone, w)| if best.is_none_or(|(_, b)| w > b) { Some((bone, w)) } else { best }).map(|(bone, _)| bone)
}

const FRAME_CLEARANCE: f64 = 1.0;
/// A frame point farther than this outside its nearest plate is beside it (in a gap between pieces), not poking through.
const POKE_REACH: f64 = 4.0;

/// Normals and tangents turn with the blended stretch (unturned, a widened plate shades black).
fn move_vertices(nif: &mut NifFile, axes: &[Option<Axis>], report: &mut EnvelopeReport, fit: impl Fn(usize, &Axis, [f64; 3]) -> ([f64; 3], f64)) {
    for shape in skinned_shapes(nif) {
        let segments: Vec<Option<usize>> = shape.bones.iter().map(|b| envelope_segment(b)).collect();
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        let views: Vec<_> = vertices
            .iter()
            .map(|v| {
                let NifValue::Struct(f) = v else { return Vec::new() };
                match (f.get("Bone Weights"), f.get("Bone Indices")) {
                    (Some(NifValue::Array(w)), Some(NifValue::Array(i))) => {
                        w.iter().zip(i).filter_map(|(w, i)| Some((super::number(Some(i))? as usize, super::number(Some(w))?))).filter(|(_, w)| *w > 0.0).collect()
                    }
                    _ => Vec::new(),
                }
            })
            .collect();
        for (vertex, bones) in vertices.iter_mut().zip(views) {
            let NifValue::Struct(fields) = vertex else { continue };
            let Some(p) = fields.get("Vertex").and_then(super::point) else { continue };
            let mut blend: Vec<(f64, [f64; 3], Option<(Axis, f64)>)> = Vec::new();
            for (bone, weight) in bones {
                let fitted = segments.get(bone).copied().flatten().and_then(|s| Some((s, axes[s]?)));
                let Some((segment, axis)) = fitted else {
                    blend.push((weight, p, None));
                    continue;
                };
                let (target, k) = fit(segment, &axis, p);
                report.max_scale = report.max_scale.max(k);
                report.min_scale = report.min_scale.min(k);
                blend.push((weight, target, Some((axis, k))));
            }
            let total: f64 = blend.iter().map(|(w, ..)| w).sum();
            if total <= 0.0 || blend.iter().all(|(_, target, _)| length(sub(*target, p)) < 1e-9) {
                continue;
            }
            let moved = blend.iter().fold([0.0; 3], |acc, (w, target, _)| add(acc, scale(*target, w / total)));
            if let Some(value) = fields.get_mut("Vertex") {
                set_point(value, moved);
            }
            let turned = |v: [f64; 3], inverse: bool| {
                let sum = blend.iter().fold([0.0; 3], |acc, (w, _, stretch)| {
                    let v = stretch.map_or(v, |(axis, k)| axis.stretch(v, if inverse { [1.0 / k; 2] } else { [k; 2] }));
                    add(acc, scale(v, *w))
                });
                if length(sum) > 1e-9 { scale(sum, 1.0 / length(sum)) } else { v }
            };
            // A normal takes the inverse-transpose of the stretch (symmetric, so its inverse); tangents the stretch.
            for (key, inverse) in [("Normal", true), ("Tangent", false)] {
                if let Some(value) = fields.get_mut(key)
                    && let Some(v) = super::point(value)
                {
                    set_point(value, turned(v, inverse));
                }
            }
            let keys = ["Bitangent X", "Bitangent Y", "Bitangent Z"];
            if let [Some(x), Some(y), Some(z)] = keys.map(|k| super::number(fields.get(k))) {
                for (k, c) in keys.iter().zip(turned([x, y, z], false)) {
                    fields.insert(k.to_string(), NifValue::Float(c));
                }
            }
            report.vertices += 1;
        }
    }
}

/// Fits every piece onto the frame in two passes, vertices in model space (after the retarget, before the rebind). First each
/// segment takes the size of `reference` (vanilla FO4 pieces posed on `skeleton`), keeping its own shape ([`segment_map`]).
/// Then the plate nearest a part of `frame` poking through it moves out over it; a helmet is rigid and passes no `frame`,
/// as the frame's collar would push its hoses out of shape.
pub fn fit_power_armor_envelope(nif: &mut NifFile, skeleton: &NifFile, reference: &[&NifFile], frame: Option<&NifFile>) -> EnvelopeReport {
    let worlds = world_by_name(skeleton);
    let axes: Vec<Option<Axis>> = ENVELOPE_SEGMENTS.iter().enumerate().map(|(segment, (start, end))| segment_axis(segment, translation(worlds.get(*start)?), translation(worlds.get(*end)?))).collect();
    let mut reference_box = vec![None::<Extent>; axes.len()];
    let mut armor_box = reference_box.clone();
    // Between its joints only: past them a segment's box takes in the next limb's plates.
    let measure = |extent: &mut Option<Extent>, axis: &Axis, p: [f64; 3]| {
        let (t, c) = axis.locate(p);
        if (0.0..=1.0).contains(&t) {
            grow(extent, c);
        }
    };
    for (p, weights) in reference.iter().flat_map(|mesh| posed_body_core_weights(mesh, skeleton)) {
        let Some(segment) = dominant(weights.iter().map(|(b, w)| (b.as_str(), *w))).and_then(envelope_segment) else { continue };
        if let Some(axis) = &axes[segment] {
            measure(&mut reference_box[segment], axis, p);
        }
    }
    for shape in skinned_shapes(nif) {
        for view in vertex_views(nif, shape.shape) {
            let Some(segment) = dominant(view.bones.iter().filter_map(|&(b, w)| Some((shape.bones.get(b)?.as_str(), w)))).and_then(envelope_segment) else { continue };
            if let Some(axis) = &axes[segment] {
                measure(&mut armor_box[segment], axis, view.position);
            }
        }
    }
    let mut maps: Vec<SegmentMap> = reference_box.iter().zip(&armor_box).map(|(r, a)| segment_map(*r, *a, MAX_SCALE)).collect();
    // A pauldron rides its upper arm and a boot its calf, and grows no more than it: against the T-51's domes a slim pauldron
    // takes the clamp, and so does a boot, which the T-51 skins whole to the foot where a legacy boot's upper rides the calf (2.2 against 1.5).
    for side in ["l", "r"] {
        let segment = |name: &str| ENVELOPE_SEGMENTS.iter().position(|(start, _)| *start == format!("{side}{name}"));
        for (rider, limb) in [("arm_collarbone", "arm_upperarm"), ("leg_foot", "leg_calf")] {
            if let (Some(rider), Some(limb)) = (segment(rider), segment(limb)) {
                maps[rider] = segment_map(reference_box[rider], armor_box[rider], maps[limb].scale);
            }
        }
    }
    let mut report = EnvelopeReport { max_scale: 1.0, min_scale: 1.0, ..Default::default() };
    move_vertices(nif, &axes, &mut report, |segment, axis, p| (maps[segment].apply(axis, p), maps[segment].scale));
    if let Some(frame) = frame {
        // Only what pokes through a plate is covered: swelling whole bands of plate over the frame left arms and legs half again as thick as FO4's.
        let frame_points: Vec<[f64; 3]> = posed_body_core_weights(frame, skeleton)
            .into_iter()
            // The frame's hands and head stay bare; its soles stand on the ground with the boots' (covered, they sank the boots under it).
            .filter(|(p, weights)| p[2] > FRAME_CLEARANCE && dominant(weights.iter().map(|(b, w)| (b.as_str(), *w))).and_then(envelope_segment).is_some())
            .map(|(p, _)| p)
            .collect();
        let shapes = skinned_shapes(nif);
        report.covered = super::body_conform::cover_points(nif, &shapes, &frame_points, FRAME_CLEARANCE, POKE_REACH);
    }
    if let Some(head) = worlds.get("head").map(translation) {
        scale_helmet(nif, head);
    }
    report
}

/// How much bigger a legacy helmet grows about the head joint, to sit in proportion on the frame.
/// shortcut: the T-51 helmet's box over the T-51b's (~1.13, rigid, so not measured like the skinned
/// pieces); measure per suit when other sets convert.
const HELMET_SCALE: f64 = 1.13;

fn scale_helmet(nif: &mut NifFile, head: [f64; 3]) {
    for shape in skinned_shapes(nif) {
        let heads: Vec<bool> = shape.bones.iter().map(|b| b.eq_ignore_ascii_case("head")).collect();
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices {
            let NifValue::Struct(fields) = vertex else { continue };
            let weight = |f: &indexmap::IndexMap<String, NifValue>| -> f64 {
                let (Some(NifValue::Array(w)), Some(NifValue::Array(i))) = (f.get("Bone Weights"), f.get("Bone Indices")) else { return 0.0 };
                w.iter().zip(i).filter(|(_, i)| super::number(Some(i)).is_some_and(|i| heads.get(i as usize) == Some(&true))).filter_map(|(w, _)| super::number(Some(w))).sum()
            };
            let w = weight(fields);
            if let Some(value) = fields.get_mut("Vertex")
                && let Some(p) = super::point(value)
                && w > 0.0
            {
                set_point(value, add(p, scale(sub(p, head), (HELMET_SCALE - 1.0) * w)));
            }
        }
    }
}

/// Keeps only `piece`'s triangles (each triangle goes to the piece its vertices weigh most). False
/// when nothing of the piece is left.
pub fn cut_to_power_armor_piece(nif: &mut NifFile, piece: PowerArmorPiece) -> bool {
    if piece == PowerArmorPiece::Helmet {
        return true;
    }
    crate::skin::first_person::cut_shapes(nif, |_, influences, triangles, bone_names| {
        let pieces: Vec<PowerArmorPiece> = bone_names.iter().map(|name| piece_of_bone(name)).collect();
        let share = |vertex: u32, of: PowerArmorPiece| -> f32 {
            influences.get(vertex as usize).map_or(0.0, |inf| inf.slots.iter().filter(|(bone, _)| pieces.get(*bone) == Some(&of)).map(|(_, w)| *w).sum())
        };
        triangles
            .iter()
            .enumerate()
            .filter(|(_, tri)| {
                let weigh = |of: PowerArmorPiece| tri.iter().map(|v| share(*v, of)).sum::<f32>();
                // The heaviest piece, ties to the earlier one, so a seam triangle lands in exactly one model.
                let (winner, _) = PowerArmorPiece::BODY.into_iter().fold((PowerArmorPiece::Torso, -1.0), |best, p| if weigh(p) > best.1 { (p, weigh(p)) } else { best });
                winner == piece
            })
            .map(|(index, _)| index)
            .collect()
    })
}

/// Points each skin bone a vanilla piece of `piece`'s kind never rides at the chest, before the rebind binds it there: FO4's
/// helmet rides only the head and chest, its body piece never the head. A legacy helmet's collar also follows the collarbones,
/// which the frame shrugs, and an outfit's neck seals the head; both stretch into spikes in game. Returns the bones moved.
pub fn ride_vanilla_piece_bones(nif: &mut NifFile, piece: PowerArmorPiece) -> usize {
    let name = |block: &crate::model::NifBlock| match block.get_field("Name") {
        Some(NifValue::String(name)) => Some(name.trim_end_matches('\0').to_ascii_lowercase()),
        _ => None,
    };
    let Some(chest) = nif.blocks.iter().find(|b| b.type_name.ends_with("Node") && name(b).as_deref() == Some("chest")).map(|b| b.block_id as i32) else { return 0 };
    let rides = |bone: &str| match piece {
        PowerArmorPiece::Helmet => matches!(bone, "head" | "chest"),
        _ => bone != "head",
    };
    let skins: Vec<usize> = nif.blocks.iter().filter(|b| b.type_name == "BSSkin::Instance").map(|b| b.block_id).collect();
    let mut moved = 0;
    for skin in skins {
        let Some(NifValue::Array(bones)) = nif.blocks[skin].get_field("Bones") else { continue };
        let strays: Vec<usize> = bones
            .iter()
            .enumerate()
            .filter(|(_, bone)| matches!(bone, NifValue::Ref(id) if usize::try_from(*id).ok().and_then(|id| nif.get_block(id)).and_then(name).is_some_and(|bone| !rides(&bone))))
            .map(|(index, _)| index)
            .collect();
        if strays.is_empty() {
            continue;
        }
        let block = &mut nif.blocks[skin];
        if let Some(NifValue::Array(bones)) = block.fields.get_mut("Bones") {
            for &index in &strays {
                bones[index] = NifValue::Ref(chest);
            }
        }
        block.original_bytes = None;
        moved += strays.len();
    }
    moved
}

/// The skinned child connect points of vanilla's `PA_T51_*.nif` (and `_1st.nif`), by which a piece's object mod model joins the frame.
fn connect_points(piece: PowerArmorPiece) -> &'static [&'static str] {
    match piece {
        PowerArmorPiece::Torso => &["C-BodyMod", "C-BatteryMod"],
        PowerArmorPiece::LeftArm => &["C-LArmMod"],
        PowerArmorPiece::RightArm => &["C-RArmMod"],
        PowerArmorPiece::LeftLeg => &["C-LLegMod"],
        PowerArmorPiece::RightLeg => &["C-RLegMod"],
        PowerArmorPiece::Helmet => &["C-HeadMod"],
    }
}

/// Gives a piece model vanilla's `CPT` block on its root: an empty frame draws a piece only through its object mod, which joins by these points.
pub fn add_power_armor_connect_points(nif: &mut NifFile, piece: PowerArmorPiece) {
    let points = connect_points(piece);
    let fields = indexmap::IndexMap::from([
        ("Name".to_string(), NifValue::String("CPT".into())),
        ("Skinned".to_string(), NifValue::Bool(true)),
        ("Num Points".to_string(), NifValue::UInt(points.len() as u64)),
        ("Point Name".to_string(), NifValue::Array(points.iter().map(|point| NifValue::String((*point).into())).collect())),
    ]);
    let cpt = nif.add_block("BSConnectPoint::Children", Some(fields)) as i32;
    let root = nif.header.footer_roots.first().map_or(0, |root| *root as usize);
    let mut extras = crate::operations::access::ref_list(nif.blocks[root].get_field("Extra Data List"));
    extras.push(cpt);
    nif.blocks[root].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    nif.blocks[root].set_field("Extra Data List", NifValue::Array(extras.into_iter().map(NifValue::Ref).collect()));
    nif.blocks[root].original_bytes = None;
    nif.rebuild_header();
}

/// A body piece's world model, like FO4's `GO_T51_LArm.nif`: the cut worn model made rigid, laid on its back (its top
/// towards -y, its front up), on the origin, with the dynamic collision ground objects get. `name` names the root and ends in `_go`.
/// shortcut: its collision is one box.
pub fn power_armor_ground_model(worn: &NifFile, name: &str) -> Result<NifFile, String> {
    let lay = |v: [f64; 3]| [v[0], -v[2], v[1]];
    let mut nif = worn.clone();
    let shapes: Vec<usize> = nif.blocks.iter().filter(|b| matches!(b.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape")).map(|b| b.block_id).collect();
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for &id in &shapes {
        let mut positions = Vec::new();
        nif.convert_block_type(id, "BSTriShape")?;
        let shape = &mut nif.blocks[id];
        let desc = shape.get_field("Vertex Desc").map(NifValue::as_i64).unwrap_or(0) as u64;
        let rigid = rigid_vertex_desc(desc).ok_or_else(|| format!("block {id}: its skin is not the last vertex attribute"))?;
        if let Some(NifValue::Array(vertices)) = shape.fields.get_mut("Vertex Data") {
            for vertex in vertices.iter_mut() {
                let NifValue::Struct(fields) = vertex else { continue };
                fields.shift_remove("Bone Weights");
                fields.shift_remove("Bone Indices");
                for key in ["Vertex", "Normal", "Tangent"] {
                    if let Some(value) = fields.get_mut(key)
                        && let Some(v) = point(value)
                    {
                        set_point(value, lay(v));
                    }
                }
                let keys = ["Bitangent X", "Bitangent Y", "Bitangent Z"];
                if let [Some(x), Some(y), Some(z)] = keys.map(|k| super::number(fields.get(k))) {
                    for (k, c) in keys.iter().zip(lay([x, y, z])) {
                        fields.insert(k.to_string(), NifValue::Float(c));
                    }
                }
                if let Some(p) = fields.get("Vertex").and_then(point) {
                    positions.push(p.map(|c| c as f32));
                    for axis in 0..3 {
                        (lo[axis], hi[axis]) = (lo[axis].min(p[axis]), hi[axis].max(p[axis]));
                    }
                }
            }
        }
        shape.original_bytes = None;
        shape.set_field("Skin", NifValue::Ref(-1));
        shape.set_field("Vertex Desc", NifValue::UInt(rigid));
        // The inventory preview turns the model about its bound; the worn model's is the whole standing suit's.
        if !positions.is_empty() {
            shape.set_field("Bounding Sphere", crate::processors::bounding_sphere(&positions));
        }
        crate::skin::first_person::refresh_data_size(shape);
    }
    if lo[0] > hi[0] {
        return Err("no geometry".into());
    }
    let on_origin = [-(lo[0] + hi[0]) / 2.0, -(lo[1] + hi[1]) / 2.0, -lo[2]];
    for &id in &shapes {
        if let Some(at) = nif.blocks[id].fields.get_mut("Translation") {
            set_point(at, on_origin);
        }
    }
    // A ground model joins nothing: the worn model's connect points stay with it.
    let root = nif.header.footer_roots.first().map_or(0, |root| *root as usize);
    let extras: Vec<i32> = crate::operations::access::ref_list(nif.blocks[root].get_field("Extra Data List"))
        .into_iter()
        .filter(|&id| usize::try_from(id).ok().and_then(|id| nif.get_block(id)).is_none_or(|block| !block.type_name.starts_with("BSConnectPoint")))
        .collect();
    nif.blocks[root].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    nif.blocks[root].set_field("Extra Data List", NifValue::Array(extras.into_iter().map(NifValue::Ref).collect()));
    let reachable = crate::skin::first_person::reachable_from_root(&nif);
    let unreachable: Vec<usize> = (0..nif.blocks.len()).filter(|id| !reachable.contains(id)).collect();
    nif.remove_blocks(&unreachable);
    nif.rebuild_header();
    let root = nif.header.footer_roots.first().map_or(0, |root| *root as usize);
    nif.blocks[root].set_field("Name", NifValue::String(name.to_string()));
    nif.blocks[root].original_bytes = None;
    let mut report = crate::convert_file::ConvertFileReport::default();
    crate::convert_file::clear_static_shape_skinned_shader_flags(&mut nif, &mut report);
    crate::convert_file::synthesize_fo76_loose_item_collision(&mut nif, &mut report, None, false);
    if !nif.blocks.iter().any(|b| b.type_name == "bhkNPCollisionObject") {
        return Err(format!("no collision: {}", report.warnings.join("; ")));
    }
    Ok(nif)
}

/// The vertex layout without its skin block, which FO4 lays out last: three words of four half weights and four indices.
pub(crate) fn rigid_vertex_desc(desc: u64) -> Option<u64> {
    const SKINNED: u64 = 0x40 << 44;
    if desc & SKINNED == 0 {
        return Some(desc);
    }
    let (words, skin_at) = (desc & 0xF, (desc >> 28) & 0xF);
    (skin_at + 3 == words).then(|| (desc & !SKINNED & !(0xF << 28) & !0xF) | (words - 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worn_piece_becomes_a_rigid_ground_model_on_the_origin() {
        let worn = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted/fo4/meshes/actors/powerarmor/characterassets/mods/pa_t51_larm.nif"));
        if !source_vfs::is_file(worn) {
            println!("skipped: {} is absent", worn.display());
            return;
        }
        let worn = NifFile::load(worn.to_path_buf()).unwrap();
        let mut ground = power_armor_ground_model(&worn, "pa_t51_larm_go").unwrap();
        let mut ground = NifFile::from_bytes(&ground.to_bytes().unwrap(), None).unwrap();
        let types: Vec<&str> = ground.blocks.iter().map(|b| b.type_name.as_str()).collect();
        assert!(!types.iter().any(|t| t.starts_with("BSSkin") || *t == "BSSubIndexTriShape"), "{types:?}");
        assert!(types.contains(&"bhkNPCollisionObject") && types.contains(&"BSXFlags"), "{types:?}");
        assert!(!types.iter().any(|t| t.starts_with("BSConnectPoint")), "joins nothing: {types:?}");
        let root = ground.header.footer_roots[0] as usize;
        assert_eq!(ground.blocks[root].get_field("Name"), Some(&NifValue::String("pa_t51_larm_go".into())));
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for shape in ground.blocks.iter().filter(|b| b.type_name == "BSTriShape") {
            assert_eq!(shape.get_field("Skin"), Some(&NifValue::Ref(-1)));
            let desc = shape.get_field("Vertex Desc").map(NifValue::as_i64).unwrap() as u64;
            assert_eq!(desc >> 44 & 0x40, 0, "no skin attribute");
            let at = shape.get_field("Translation").and_then(point).unwrap();
            let Some(NifValue::Struct(bound)) = shape.get_field("Bounding Sphere") else { panic!("no bound") };
            let (centre, radius) = (add(point(&bound["Center"]).unwrap(), at), super::super::number(bound.get("Radius")).unwrap());
            let Some(NifValue::Array(vertices)) = shape.get_field("Vertex Data") else { panic!("no vertices") };
            for vertex in vertices {
                let NifValue::Struct(fields) = vertex else { panic!() };
                assert!(!fields.contains_key("Bone Weights"));
                let p = add(point(&fields["Vertex"]).unwrap(), at);
                assert!(length(sub(p, centre)) <= radius + 0.1, "the bound holds the laid-down piece");
                for axis in 0..3 {
                    (lo[axis], hi[axis]) = (lo[axis].min(p[axis]), hi[axis].max(p[axis]));
                }
            }
        }
        assert!(lo[2].abs() < 0.1 && (lo[0] + hi[0]).abs() < 0.1 && (lo[1] + hi[1]).abs() < 0.1, "stands on the origin: {lo:?} {hi:?}");
        assert!(hi[1] - lo[1] > 2.0 * (hi[2] - lo[2]), "the arm lies down along y: {lo:?} {hi:?}");
        let _ = ground.to_bytes().unwrap();
    }

    #[test]
    fn trunk_carries_the_legacy_pelvis_and_neck_onto_the_frame() {
        let at = |p: [f64; 3]| [[1.0, 0.0, 0.0, p[0]], [0.0, 1.0, 0.0, p[1]], [0.0, 0.0, 1.0, p[2]], [0.0, 0.0, 0.0, 1.0]];
        let target: HashMap<String, BindMatrix> =
            [("pelvis", [0.0, -3.7, 89.4]), ("neck", [0.0, -6.6, 130.6]), ("head", [0.0, -3.5, 138.2])].into_iter().map(|(n, p)| (n.to_string(), at(p))).collect();
        let mut fits = HashMap::new();
        add_trunk_and_head_fits(&mut fits, &target);
        let close = |a: [f64; 3], b: [f64; 3]| length(sub(a, b)) < 1e-6;
        let trunk = fit_for(None, &fits).unwrap();
        assert!(close(trunk.apply(LEGACY_PELVIS), [0.0, -3.7, 89.4]));
        assert!(close(trunk.apply(LEGACY_NECK), [0.0, -6.6, 130.6]));
        assert!(close(fit_for(Some("neck"), &fits).unwrap().apply(LEGACY_NECK), [0.0, -6.6, 130.6]));
        let head = fit_for(Some("head"), &fits).unwrap();
        assert!(close(head.apply(add(LEGACY_HEAD, [1.0, 2.0, 3.0])), [1.0, -1.5, 141.2]));
    }

    #[test]
    fn a_segment_takes_the_reference_size_with_one_scale_centre_on_centre() {
        let boxed = |lo: [f64; 2], hi: [f64; 2]| Some(Extent { lo, hi });
        let map = segment_map(boxed([-9.0, -6.0], [9.0, 12.0]), boxed([-5.0, -5.0], [5.0, 5.0]), MAX_SCALE);
        assert!((map.scale - 1.8).abs() < 1e-9 && (map.offset[0]).abs() < 1e-9 && (map.offset[1] - 3.0).abs() < 1e-9);
        let deep = segment_map(boxed([-5.0, -5.0], [5.0, 15.0]), boxed([-5.0, -5.0], [5.0, 5.0]), MAX_SCALE);
        assert!((deep.scale - 2f64.sqrt()).abs() < 1e-9);
        assert_eq!(segment_map(boxed([-90.0, -90.0], [90.0, 90.0]), boxed([-1.0, -1.0], [1.0, 1.0]), MAX_SCALE).scale, MAX_SCALE);
        assert_eq!(segment_map(None, boxed([-1.0, -1.0], [1.0, 1.0]), MAX_SCALE), IDENTITY);
        assert_eq!(segment_map(boxed([-90.0, -90.0], [90.0, 90.0]), boxed([-1.0, -1.0], [1.0, 1.0]), 1.3).scale, 1.3, "a pauldron stays under its arm's scale");
    }

    /// The legacy foot -> toe is about the frame's length (13.1, 13.0) but 12 degrees shallower.
    #[test]
    fn a_boot_moves_level_onto_the_frame_ankle() {
        let at = |p: [f64; 3]| [[1.0, 0.0, 0.0, p[0]], [0.0, 1.0, 0.0, p[1]], [0.0, 0.0, 1.0, p[2]], [0.0, 0.0, 0.0, 1.0]];
        let source = HashMap::from([("lleg_foot".to_string(), [6.6, -2.0, 7.1]), ("lleg_toe1".to_string(), [8.2, 9.6, 1.2])]);
        let target = HashMap::from([("lleg_foot".to_string(), at([-19.5, -3.4, 8.1])), ("lleg_toe1".to_string(), at([-19.0, 6.7, 0.0]))]);
        let mut fits = super::super::bone_fits(&source, &target);
        let close = |a: [f64; 3], b: [f64; 3]| length(sub(a, b)) < 1e-9;
        assert!(!close(fits["lleg_foot"].apply([7.0, 12.0, 0.0]), [-19.1, 10.6, 0.0]), "matched, the toe joints turn the boot");
        keep_feet_level(&mut fits);
        let foot = fits["lleg_foot"];
        assert!(close(foot.apply([6.6, -2.0, 7.1]), [-19.5, -3.4, 8.1]));
        assert!(close(foot.apply([5.0, -6.0, 0.0]), [-21.1, -7.4, 0.0]) && close(foot.apply([7.0, 12.0, 0.0]), [-19.1, 10.6, 0.0]), "heel and toe stay on the ground");
    }

    /// The PA ankle sits 8 over the toe joint, 10 behind it: a boot widens about the plumb line from the ankle.
    #[test]
    fn a_boot_grows_about_a_plumb_line_and_keeps_its_sole_flat() {
        let foot = ENVELOPE_SEGMENTS.iter().position(|(start, _)| *start == "lleg_foot").unwrap();
        let axis = segment_axis(foot, [-19.5, -3.4, 8.1], [-19.0, 6.7, 0.0]).unwrap();
        assert!((axis.dir[2] + 1.0).abs() < 1e-12 && (axis.len - 8.1).abs() < 1e-12, "straight down to the ground");
        assert!(segment_axis(0, [0.0, 0.0, 90.0], [0.0, 5.0, 130.0]).unwrap().dir[2] > 0.9, "other segments keep their slope");
        let map = SegmentMap { scale: 1.5, offset: [2.0, -3.0] };
        for p in [[-24.0, -8.0, 0.0], [-15.0, 9.0, 0.0], [-20.0, 2.0, 0.0]] {
            assert!(map.apply(&axis, p)[2].abs() < 1e-12, "{p:?} stays on the ground");
        }
    }

}
