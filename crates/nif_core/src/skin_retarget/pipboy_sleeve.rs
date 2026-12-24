//! FO4's Pip-Boy sleeve swap, built for translated outfits the way vanilla outfits carry it.
//! A vanilla body outfit has, inside its left-arm segment, two sub-segments over the same forearm sleeve: user index 60
//! (the sleeve as modelled) and 160 (the same sleeve pulled in tight to the arm), both with Bone ID = crc("larm_forearm1").
//! With the Pip-Boy slot (60) filled FO4 hides 60 and shows 160, so the device sits on the sleeve. Translated outfits get the
//! same: the forearm triangles become 60 and a copy pulled in to just over the FO4 body's forearm surface becomes 160.

use std::collections::HashMap;

use indexmap::IndexMap;

use super::{
    BindMatrix, BoneFit, SkinnedShape, add, cross, dot, is_finger, joint, length, number, point, posed_vertices, rotation_between, scale,
    set_point, skinned_shapes, sub, translation, triangles, turn_frame, vertex_views, world_by_name,
};
use crate::model::{NifFile, NifValue};
use crate::skeleton_repose::{local_of, mat4_mul, node_order_and_parents};

const PIPBOY_SLOT: u32 = 60;
const PIPBOY_ON: u32 = 160;
const BONE: &str = "larm_forearm1";
/// The tight sleeve sits this far off the body's forearm surface (vanilla: ~0.2 under sub-segment 60).
const SLEEVE_GAP: f64 = 0.25;
/// From the elbow the pull-in ramps up over this length, so 60 and 160 meet without a step.
const ELBOW_RAMP: f64 = 3.0;
const WRIST_OVERHANG: f64 = 1.5;
const ALONG_BIN: f64 = 2.0;
const SECTORS: usize = 8;
/// With the device known, the tight copy only clears its inner shell by this much, and the pull
/// ramps in over `DEVICE_RAMP` from the device's elbow-side rim, so the step hides inside it.
const DEVICE_GAP: f64 = 0.25;
const DEVICE_RAMP: f64 = 1.5;

/// The target body's left forearm surface: per (along, angle) cell the outermost body radius.
pub(super) struct Forearm {
    origin: [f64; 3],
    axis: [f64; 3],
    frame: [[f64; 3]; 2],
    length: f64,
    radius: Vec<[Option<f64>; SECTORS]>,
    /// The worn Pip-Boy's innermost radius per cell, and where along the forearm it starts.
    device: Vec<[Option<f64>; SECTORS]>,
    device_start: Option<f64>,
}

fn is_forearm_bone(name: &str) -> bool {
    name.starts_with("larm_forearm") || name == "larm_hand"
}

impl Forearm {
    fn new(origin: [f64; 3], hand: [f64; 3]) -> Option<Self> {
        let len = length(sub(hand, origin));
        if len < 1.0 {
            return None;
        }
        let axis = scale(sub(hand, origin), 1.0 / len);
        let up = if axis[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
        let first = cross(axis, up);
        let first = scale(first, 1.0 / length(first));
        let bins = ((len + WRIST_OVERHANG) / ALONG_BIN).ceil() as usize + 1;
        Some(Self {
            origin,
            axis,
            frame: [first, cross(axis, first)],
            length: len,
            radius: vec![[None; SECTORS]; bins],
            device: vec![[None; SECTORS]; bins],
            device_start: None,
        })
    }

    fn locate(&self, p: [f64; 3]) -> (f64, f64, usize) {
        let local = sub(p, self.origin);
        let along = dot(local, self.axis);
        let off = sub(local, scale(self.axis, along));
        let angle = dot(off, self.frame[1]).atan2(dot(off, self.frame[0])) + std::f64::consts::PI;
        let sector = ((angle / std::f64::consts::TAU * SECTORS as f64) as usize).min(SECTORS - 1);
        (along, length(off), sector)
    }

    fn bin(&self, along: f64) -> Option<usize> {
        (0.0..=self.length + WRIST_OVERHANG).contains(&along).then(|| ((along / ALONG_BIN) as usize).min(self.radius.len() - 1))
    }

    fn add_body_point(&mut self, p: [f64; 3]) {
        let (along, radial, sector) = self.locate(p);
        if let Some(bin) = self.bin(along) {
            let cell = &mut self.radius[bin][sector];
            *cell = Some(cell.map_or(radial, |r| r.max(radial)));
        }
    }

    fn add_device_point(&mut self, p: [f64; 3]) {
        let (along, radial, sector) = self.locate(p);
        if let Some(bin) = self.bin(along) {
            let cell = &mut self.device[bin][sector];
            *cell = Some(cell.map_or(radial, |r| r.min(radial)));
            self.device_start = Some(self.device_start.map_or(along, |s| s.min(along)));
        }
    }

    /// The Pip-Boy model (`PipboyLowPlayer.nif`, parented to `PipboyBone` by its `Prn`) placed at `attach`.
    fn add_device(&mut self, device: &NifFile, attach: &BindMatrix) {
        let (order, parents) = node_order_and_parents(device);
        let mut world: HashMap<usize, BindMatrix> = HashMap::new();
        for id in order {
            let parent = parents.get(&id).and_then(|p| world.get(p)).unwrap_or(attach);
            world.insert(id, mat4_mul(parent, &local_of(&device.blocks[id])));
        }
        for (node, node_world) in &world {
            let Some(NifValue::Array(children)) = device.blocks[*node].get_field("Children") else { continue };
            for child in children {
                let NifValue::Ref(shape) = child else { continue };
                let Some(block) = usize::try_from(*shape).ok().and_then(|id| device.blocks.get(id)) else { continue };
                if block.get_field("Vertex Data").is_none() {
                    continue;
                }
                let shape_world = mat4_mul(node_world, &local_of(block));
                for view in vertex_views(device, block.block_id) {
                    self.add_device_point(super::transform(&shape_world, view.position));
                }
            }
        }
    }

    fn body_radius(&self, along: f64, sector: usize) -> Option<f64> {
        let bin = self.bin(along)?;
        (0..self.radius.len())
            .filter_map(|b| self.radius[b][sector].map(|r| (b.abs_diff(bin), r)))
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, r)| r)
    }

    /// Where the tight (sub-segment 160) copy of a sleeve vertex goes, `None` off the forearm.
    fn pulled_in(&self, p: [f64; 3]) -> Option<[f64; 3]> {
        let (along, radial, sector) = self.locate(p);
        let body = self.body_radius(along, sector)? + SLEEVE_GAP;
        // Pulling the sleeve all the way in shrinks jacket sleeves 3.5 units and opens holes where the device does not cover
        // them; it only has to clear the device.
        let (target, t) = match self.device_start {
            Some(start) => match self.bin(along).and_then(|bin| self.device[bin][sector]) {
                Some(inner) => ((inner - DEVICE_GAP).max(body).min(radial), ((along - start) / DEVICE_RAMP).clamp(0.0, 1.0)),
                None => (radial, 0.0),
            },
            None => (body.min(radial), (along / ELBOW_RAMP).clamp(0.0, 1.0)),
        };
        let blend = t * t * (3.0 - 2.0 * t);
        if radial < 1e-6 {
            return Some(p);
        }
        let off = sub(sub(p, self.origin), scale(self.axis, along));
        Some(add(p, scale(off, (target - radial) / radial * blend)))
    }
}

pub(super) fn body_forearm(body: &NifFile, skeleton: &NifFile, device: Option<&NifFile>) -> Option<Forearm> {
    let worlds: HashMap<String, BindMatrix> = world_by_name(skeleton);
    let mut forearm = Forearm::new(translation(joint(&worlds, BONE)?), translation(joint(&worlds, "larm_hand")?))?;
    for shape in skinned_shapes(body) {
        let views = vertex_views(body, shape.shape);
        for (view, posed) in views.iter().zip(posed_vertices(body, &shape, &worlds)) {
            let Some(p) = posed else { continue };
            let share: f64 = view.bones.iter().filter(|(b, _)| shape.bones.get(*b).is_some_and(|n| is_forearm_bone(n))).map(|(_, w)| w).sum();
            if share >= 0.5 {
                forearm.add_body_point(p);
            }
        }
    }
    if let (Some(device), Some(attach)) = (device, joint(&worlds, "pipboybone")) {
        forearm.add_device(device, attach);
    }
    forearm.radius.iter().flatten().any(Option::is_some).then_some(forearm)
}

fn uint_field(fields: &IndexMap<String, NifValue>, key: &str) -> u64 {
    number(fields.get(key)).unwrap_or(0.0) as u64
}

fn struct_of(entries: impl IntoIterator<Item = (&'static str, NifValue)>) -> NifValue {
    NifValue::Struct(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `BipedAnim::HideShowSkinParts` reads a sub-segment user index of 30-61 as a biped slot (hidden
/// unless the piece is worn in it) and hides 100-102; anything else is always drawn.
fn kept_user_index(parent: usize) -> u32 {
    u32::try_from(parent).ok().filter(|&index| index < 30).unwrap_or(0)
}

fn per_segment(user_index: u32, bone_id: u32) -> NifValue {
    struct_of([
        ("User Index", NifValue::UInt(u64::from(user_index))),
        ("Bone ID", NifValue::UInt(u64::from(bone_id))),
        ("Num Cut Offsets", NifValue::UInt(0)),
        ("Cut Offsets", NifValue::Array(Vec::new())),
    ])
}

fn sleeve_of(nif: &NifFile, shape: &SkinnedShape, forearm: &Forearm) -> (Vec<[f64; 3]>, Vec<[usize; 3]>, Vec<Option<[f64; 3]>>, Vec<bool>) {
    let views = vertex_views(nif, shape.shape);
    let tris = triangles(&nif.blocks[shape.shape]);
    // A hand mesh (bare hands, gloves) gets no tight copy: vanilla malehands.nif has none, and FO4
    // gloves swap to a modelled Pip-Boy glove instead.
    let hand_mesh = shape.bones.iter().any(|bone| is_finger(bone.strip_suffix("_skin").unwrap_or(bone)));
    let pulled: Vec<Option<[f64; 3]>> = views
        .iter()
        .map(|v| {
            if hand_mesh {
                return None;
            }
            let share: f64 = v.bones.iter().filter(|(b, _)| shape.bones.get(*b).is_some_and(|n| is_forearm_bone(n))).map(|(_, w)| w).sum();
            if share < 0.5 {
                return None;
            }
            forearm.pulled_in(v.position)
        })
        .collect();
    let sleeve = tris.iter().map(|t| t.iter().all(|&v| pulled.get(v).copied().flatten().is_some())).collect();
    (views.iter().map(|v| v.position).collect(), tris, pulled, sleeve)
}

fn position_key(p: [f64; 3]) -> [i64; 3] {
    p.map(|c| (c * 1000.0).round() as i64)
}

/// Where sleeve triangles meet geometry that stays when the Pip-Boy is on, in any of `shapes` (an elbow ring can be its own
/// shape next to the sleeve): the tight copy must not leave these points, or the arm opens a hole there.
pub(super) fn sleeve_seam(nif: &NifFile, shapes: &[SkinnedShape], forearm: &Forearm) -> Vec<[f64; 3]> {
    let (mut sleeve_points, mut kept_points) = (HashMap::new(), std::collections::HashSet::new());
    for shape in shapes {
        let (positions, tris, _, sleeve) = sleeve_of(nif, shape, forearm);
        for (t, is_sleeve) in tris.iter().zip(sleeve) {
            for &v in t {
                let Some(&p) = positions.get(v) else { continue };
                if is_sleeve {
                    sleeve_points.insert(position_key(p), p);
                } else {
                    kept_points.insert(position_key(p));
                }
            }
        }
    }
    sleeve_points.into_iter().filter(|(key, _)| kept_points.contains(key)).map(|(_, p)| p).collect()
}

/// Shades the forearm as one cloth where two of `shapes` meet on it. FNV's forearm and upper arm part by
/// 40 degrees there, which the rolled cuff it draws with the Pip-Boy on hides; FO4 draws no such cuff.
pub(super) fn smooth_shape_seams(nif: &mut NifFile, shapes: &[SkinnedShape], forearm: &Forearm) {
    let at = |fields: &IndexMap<String, NifValue>| Some((position_key(point(fields.get("Vertex")?)?), point(fields.get("Normal")?)?));
    let mut sleeve = std::collections::HashSet::new();
    let mut met: HashMap<[i64; 3], ([f64; 3], usize, bool)> = HashMap::new();
    for shape in shapes {
        let (positions, _, pulled, _) = sleeve_of(nif, shape, forearm);
        sleeve.extend(positions.iter().zip(&pulled).filter(|(_, pulled)| pulled.is_some()).map(|(&p, _)| position_key(p)));
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].get_field("Vertex Data") else { continue };
        for vertex in vertices {
            if let NifValue::Struct(fields) = vertex
                && let Some((key, normal)) = at(fields)
            {
                let (sum, first, shared) = met.entry(key).or_insert(([0.0; 3], shape.shape, false));
                *sum = add(*sum, normal);
                *shared |= *first != shape.shape;
            }
        }
    }
    met.retain(|key, (_, _, shared)| *shared && sleeve.contains(key));
    for shape in shapes {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices {
            let NifValue::Struct(fields) = vertex else { continue };
            let Some((key, normal)) = at(fields) else { continue };
            let Some(&(sum, ..)) = met.get(&key) else { continue };
            // The inside of a thick cuff keeps facing in.
            if dot(normal, sum) <= 1e-6 {
                continue;
            }
            let (from, to) = (scale(normal, 1.0 / length(normal)), scale(sum, 1.0 / length(sum)));
            let turn = BoneFit { source_joint: [0.0; 3], target_joint: [0.0; 3], segment: Some((from, to, rotation_between(from, to), 1.0)) };
            turn_frame(fields, &[(turn, 1.0)]);
        }
    }
}

/// Adds the 60/160 sleeve sub-segments to one shape; returns the sleeve triangle count (0 = no
/// forearm sleeve, a hand mesh, or the shape already carries sub-segments).
pub(super) fn add_pipboy_sleeve(nif: &mut NifFile, shape: &SkinnedShape, forearm: &Forearm, seam: &[[f64; 3]]) -> usize {
    let block = &nif.blocks[shape.shape];
    if block.type_name != "BSSubIndexTriShape" || block.get_field("Segment Data").is_some() {
        return 0;
    }
    let Some(NifValue::Array(parents)) = block.get_field("Segment") else { return 0 };
    let parents: Vec<(u64, u64, u64)> = parents
        .iter()
        .filter_map(|parent| match parent {
            NifValue::Struct(f) => Some((uint_field(f, "Start Index") / 3, uint_field(f, "Num Primitives"), uint_field(f, "User Index"))),
            _ => None,
        })
        .collect();
    let (positions, tris, pulled, sleeve) = sleeve_of(nif, shape, forearm);
    let pulled: Vec<Option<[f64; 3]>> = pulled
        .iter()
        .zip(&positions)
        .map(|(target, &p)| {
            let target = (*target)?;
            let distance = seam.iter().map(|q| length(sub(*q, p))).fold(f64::INFINITY, f64::min);
            let t = (distance / ELBOW_RAMP).clamp(0.0, 1.0);
            Some(add(p, scale(sub(target, p), t * t * (3.0 - 2.0 * t))))
        })
        .collect();
    let sleeve_count = sleeve.iter().filter(|s| **s).count();
    if sleeve_count == 0 {
        return 0;
    }
    let parent_of = |tri: usize| parents.iter().position(|&(start, count, _)| (start..start + count).contains(&(tri as u64)));
    let mut votes: HashMap<usize, usize> = HashMap::new();
    for tri in (0..tris.len()).filter(|&t| sleeve[t]) {
        *votes.entry(parent_of(tri).unwrap_or(0)).or_default() += 1;
    }
    let sleeve_parent = votes.into_iter().max_by_key(|&(index, n)| (n, std::cmp::Reverse(index))).map_or(0, |(index, _)| index);

    let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].get_field("Vertex Data").cloned() else { return 0 };
    let mut vertices = vertices;
    let mut copy_of: HashMap<usize, usize> = HashMap::new();
    let mut copy = |v: usize, vertices: &mut Vec<NifValue>| {
        *copy_of.entry(v).or_insert_with(|| {
            let mut vertex = vertices[v].clone();
            if let (NifValue::Struct(fields), Some(p)) = (&mut vertex, pulled[v])
                && let Some(value) = fields.get_mut("Vertex")
            {
                set_point(value, p);
            }
            vertices.push(vertex);
            vertices.len() - 1
        })
    };

    let mut order: Vec<[usize; 3]> = Vec::with_capacity(tris.len() + sleeve_count);
    let mut segments = Vec::new();
    let mut shared = Vec::new();
    let mut starts = Vec::new();
    let bone_id = materials_native::cdb::bethesda_crc32(BONE.as_bytes());
    for (index, &(_, _, user_index)) in parents.iter().enumerate() {
        let start = order.len();
        order.extend((0..tris.len()).filter(|&t| !sleeve[t] && parent_of(t) == Some(index)).map(|t| tris[t]));
        if index == 0 {
            order.extend((0..tris.len()).filter(|&t| !sleeve[t] && parent_of(t).is_none()).map(|t| tris[t]));
        }
        starts.push(NifValue::UInt(shared.len() as u64));
        let parent_entry = shared.len() as u64;
        shared.push(per_segment(index as u32, u32::MAX));
        let mut subs = Vec::new();
        if index == sleeve_parent {
            // FO4 draws only the sub-segment ranges of a segment that has any, so the parent's own
            // triangles need one too (vanilla sleeves tile their parent the same way).
            if order.len() > start {
                subs.push(struct_of([
                    ("Start Index", NifValue::UInt(start as u64 * 3)),
                    ("Num Primitives", NifValue::UInt((order.len() - start) as u64)),
                    ("Parent Array Index", NifValue::UInt(parent_entry)),
                    ("Unused", NifValue::UInt(0)),
                ]));
                shared.push(per_segment(kept_user_index(index), u32::MAX));
            }
            let sleeve_tris: Vec<[usize; 3]> = (0..tris.len()).filter(|&t| sleeve[t]).map(|t| tris[t]).collect();
            for (user, list) in [(PIPBOY_SLOT, sleeve_tris.clone()), (PIPBOY_ON, sleeve_tris.iter().map(|t| t.map(|v| copy(v, &mut vertices))).collect())] {
                subs.push(struct_of([
                    ("Start Index", NifValue::UInt(order.len() as u64 * 3)),
                    ("Num Primitives", NifValue::UInt(list.len() as u64)),
                    ("Parent Array Index", NifValue::UInt(parent_entry)),
                    ("Unused", NifValue::UInt(0)),
                ]));
                shared.push(per_segment(user, bone_id));
                order.extend(list);
            }
        }
        segments.push(struct_of([
            ("Start Index", NifValue::UInt(start as u64 * 3)),
            ("Num Primitives", NifValue::UInt((order.len() - start) as u64)),
            ("Parent Array Index", NifValue::UInt(u64::from(u32::MAX))),
            ("Num Sub Segments", NifValue::UInt(subs.len() as u64)),
            ("Sub Segment", NifValue::Array(subs)),
            ("User Index", NifValue::UInt(user_index)),
        ]));
    }

    let shape_block = &mut nif.blocks[shape.shape];
    let stride_words = number(shape_block.get_field("Vertex Desc")).map_or(0, |d| d as u64 & 0x0f);
    let (segment_count, total) = (segments.len() as u64, shared.len() as u64);
    shape_block.set_field("Num Vertices", NifValue::UInt(vertices.len() as u64));
    if shape_block.get_field("Data Size").is_some() {
        shape_block.set_field("Data Size", NifValue::UInt(stride_words * 4 * vertices.len() as u64 + order.len() as u64 * 6));
    }
    shape_block.set_field("Vertex Data", NifValue::Array(vertices));
    shape_block.set_field("Num Primitives", NifValue::UInt(order.len() as u64));
    // The writer sizes the triangle list by this count.
    if shape_block.get_field("Num Triangles").is_some() {
        shape_block.set_field("Num Triangles", NifValue::UInt(order.len() as u64));
    }
    shape_block.set_field(
        "Triangles",
        NifValue::Array(
            order.iter().map(|t| struct_of([("v1", NifValue::UInt(t[0] as u64)), ("v2", NifValue::UInt(t[1] as u64)), ("v3", NifValue::UInt(t[2] as u64))])).collect(),
        ),
    );
    shape_block.set_field("Num Segments", NifValue::UInt(segment_count));
    shape_block.set_field("Total Segments", NifValue::UInt(total));
    shape_block.set_field("Segment", NifValue::Array(segments));
    shape_block.set_field(
        "Segment Data",
        struct_of([
            ("Num Segments", NifValue::UInt(segment_count)),
            ("Total Segments", NifValue::UInt(total)),
            ("Segment Starts", NifValue::Array(starts)),
            ("Per Segment Data", NifValue::Array(shared)),
            ("SSF File", NifValue::String(String::new())),
        ]),
    );
    sleeve_count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tight_copy_hugs_the_body_and_meets_the_sleeve_at_the_elbow() {
        let mut forearm = Forearm::new([0.0; 3], [10.0, 0.0, 0.0]).unwrap();
        for along in 0..=11 {
            for k in 0..16 {
                let a = k as f64 / 16.0 * std::f64::consts::TAU;
                forearm.add_body_point([along as f64, 2.0 * a.cos(), 2.0 * a.sin()]);
            }
        }
        let mid = forearm.pulled_in([6.0, 0.0, 4.0]).unwrap();
        assert!((mid[2] - (2.0 + SLEEVE_GAP)).abs() < 0.2, "{mid:?}");
        assert!((mid[0] - 6.0).abs() < 1e-9);
        assert_eq!(forearm.pulled_in([0.0, 4.0, 0.0]).unwrap(), [0.0, 4.0, 0.0]);
        assert_eq!(forearm.pulled_in([5.0, 0.0, 2.1]).unwrap(), [5.0, 0.0, 2.1]);
        assert!(forearm.pulled_in([-5.0, 0.0, 4.0]).is_none());
        assert!(forearm.pulled_in([20.0, 0.0, 4.0]).is_none());
    }

    fn vertex(p: [f64; 3], bone: u64) -> NifValue {
        struct_of([
            ("Vertex", struct_of([("x", NifValue::Float(p[0])), ("y", NifValue::Float(p[1])), ("z", NifValue::Float(p[2]))])),
            ("Bone Weights", NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0)])),
            ("Bone Indices", NifValue::Array(vec![NifValue::UInt(bone), NifValue::UInt(0)])),
        ])
    }

    /// Vertices 0-2: `chest` (bone 0); 3-5: forearm sleeve 4 off the axis (bone 1).
    fn sleeve_fixture(chest: [[f64; 3]; 3]) -> (NifFile, SkinnedShape, Forearm) {
        let mut forearm = Forearm::new([0.0; 3], [10.0, 0.0, 0.0]).unwrap();
        for along in 0..=11 {
            for k in 0..16 {
                let a = k as f64 / 16.0 * std::f64::consts::TAU;
                forearm.add_body_point([along as f64, 2.0 * a.cos(), 2.0 * a.sin()]);
            }
        }
        let verts = vec![
            vertex(chest[0], 0),
            vertex(chest[1], 0),
            vertex(chest[2], 0),
            vertex([5.0, 0.0, 4.0], 1),
            vertex([7.0, 0.0, 4.0], 1),
            vertex([6.0, 0.5, 4.0], 1),
        ];
        let tri = |a: u64, b: u64, c: u64| struct_of([("v1", NifValue::UInt(a)), ("v2", NifValue::UInt(b)), ("v3", NifValue::UInt(c))]);
        let parent = |start: u64, count: u64, user: u64| {
            struct_of([
                ("Start Index", NifValue::UInt(start * 3)),
                ("Num Primitives", NifValue::UInt(count)),
                ("Parent Array Index", NifValue::UInt(u64::from(u32::MAX))),
                ("Num Sub Segments", NifValue::UInt(0)),
                ("Sub Segment", NifValue::Array(Vec::new())),
                ("User Index", NifValue::UInt(user)),
            ])
        };
        let mut nif = NifFile::default();
        let mut block = crate::model::NifBlock::new(0, "BSSubIndexTriShape");
        block.set_field("Vertex Desc", NifValue::UInt(8));
        block.set_field("Data Size", NifValue::UInt(0));
        block.set_field("Num Triangles", NifValue::UInt(2));
        block.set_field("Vertex Data", NifValue::Array(verts));
        block.set_field("Triangles", NifValue::Array(vec![tri(3, 4, 5), tri(0, 1, 2)]));
        block.set_field("Segment", NifValue::Array(vec![parent(0, 1, 37), parent(1, 1, 33)]));
        nif.blocks.push(block);
        (nif, SkinnedShape { shape: 0, bones: vec!["spine2".into(), "larm_forearm1_skin".into()] }, forearm)
    }

    #[test]
    fn two_shapes_meeting_on_the_forearm_shade_as_one() {
        let (mut nif, shape, forearm) = sleeve_fixture([[-20.0, 0.0, 0.0], [-20.0, 1.0, 0.0], [-20.0, 0.0, 1.0]]);
        let mut other = nif.blocks[0].clone();
        other.block_id = 1;
        nif.blocks.push(other);
        let normals = [[0.0, 0.0, 1.0], [1.0, 0.0, 0.0]];
        for (block, normal) in nif.blocks.iter_mut().zip(normals) {
            let Some(NifValue::Array(vertices)) = block.fields.get_mut("Vertex Data") else { panic!() };
            for vertex in vertices {
                let NifValue::Struct(fields) = vertex else { panic!() };
                fields.insert("Normal".to_string(), NifValue::Vec3(normal));
            }
        }
        let shapes = [shape.clone(), SkinnedShape { shape: 1, ..shape }];
        smooth_shape_seams(&mut nif, &shapes, &forearm);
        for (block, source) in nif.blocks.iter().zip(normals) {
            let Some(NifValue::Array(vertices)) = block.get_field("Vertex Data") else { panic!() };
            let normal = |v: usize| match &vertices[v] {
                NifValue::Struct(fields) => point(&fields["Normal"]).unwrap(),
                other => panic!("{other:?}"),
            };
            assert!(length(sub(normal(3), [0.5f64.sqrt(), 0.0, 0.5f64.sqrt()])) < 1e-5, "the sleeve: {:?}", normal(3));
            assert_eq!(normal(0), source.map(f64::from), "the chest is not the sleeve's to shade");
        }
    }

    #[test]
    fn tight_copy_stays_welded_where_the_sleeve_meets_kept_geometry() {
        // A non-sleeve triangle shares the sleeve's vertex at [5, 0, 4] (FNV's elbow ring and Arms).
        let (mut nif, shape, forearm) = sleeve_fixture([[5.0, 0.0, 4.0], [4.0, 0.0, 4.0], [4.0, 1.0, 4.0]]);
        let seam = sleeve_seam(&nif, std::slice::from_ref(&shape), &forearm);
        assert_eq!(seam, [[5.0, 0.0, 4.0]]);
        assert_eq!(add_pipboy_sleeve(&mut nif, &shape, &forearm, &seam), 1);
        let tris = triangles(&nif.blocks[0]);
        let views = vertex_views(&nif, 0);
        let tight = tris[1].map(|v| views[v].position);
        assert_eq!(tight[0], [5.0, 0.0, 4.0], "on the seam: not pulled");
        assert!(tight[1][2] < 4.0 && tight[1][2] > 2.0 + SLEEVE_GAP, "2 off the seam: partly pulled {:?}", tight[1]);
    }

    #[test]
    fn sleeve_triangles_become_subsegments_60_and_160_of_their_parent() {
        let (mut nif, shape, forearm) = sleeve_fixture([[-20.0, 0.0, 0.0], [-20.0, 1.0, 0.0], [-20.0, 0.0, 1.0]]);
        assert_eq!(add_pipboy_sleeve(&mut nif, &shape, &forearm, &[]), 1);

        let block = &nif.blocks[0];
        assert_eq!(number(block.get_field("Num Vertices")), Some(9.0));
        assert_eq!(number(block.get_field("Total Segments")), Some(4.0));
        assert_eq!(number(block.get_field("Num Triangles")), Some(3.0));
        assert_eq!(number(block.get_field("Data Size")), Some((8 * 4 * 9 + 3 * 6) as f64));
        let Some(NifValue::Array(segments)) = block.get_field("Segment") else { panic!() };
        let NifValue::Struct(sleeve_parent) = &segments[0] else { panic!() };
        assert_eq!(uint_field(sleeve_parent, "Num Primitives"), 2);
        let Some(NifValue::Array(subs)) = sleeve_parent.get("Sub Segment") else { panic!() };
        let starts: Vec<u64> = subs.iter().map(|s| match s { NifValue::Struct(f) => uint_field(f, "Start Index"), _ => 99 }).collect();
        assert_eq!(starts, [0, 3]);
        let Some(NifValue::Struct(data)) = block.get_field("Segment Data") else { panic!() };
        let Some(NifValue::Array(entries)) = data.get("Per Segment Data") else { panic!() };
        let users: Vec<(u64, u64)> =
            entries.iter().map(|e| match e { NifValue::Struct(f) => (uint_field(f, "User Index"), uint_field(f, "Bone ID")), _ => (0, 0) }).collect();
        let bone = u64::from(materials_native::cdb::bethesda_crc32(b"larm_forearm1"));
        assert_eq!(bone, 555_897_304, "vanilla Vault111Suit's sleeve Bone ID");
        assert_eq!(users, [(0, u64::from(u32::MAX)), (60, bone), (160, bone), (1, u64::from(u32::MAX))]);
        let tris = triangles(block);
        let views = vertex_views(&nif, 0);
        assert_eq!(views[tris[0][0]].position, [5.0, 0.0, 4.0]);
        assert!((views[tris[1][0]].position[2] - (2.0 + SLEEVE_GAP)).abs() < 1e-6);
        assert_eq!(views[tris[2][0]].position[0], -20.0);
        assert_eq!(add_pipboy_sleeve(&mut nif, &shape, &forearm, &[]), 0);
    }

    #[test]
    fn kept_sub_segments_never_take_a_biped_slot_index() {
        assert_eq!(kept_user_index(3), 3);
        // Parent 49 would read as the Mouth slot and hide the left torso.
        for parent in [30, 49, 61, 100, 101, 102, 300] {
            let user = kept_user_index(parent);
            assert!(!(30..=61).contains(&user) && !(100..=102).contains(&user), "{parent} -> {user}");
        }
    }
}
