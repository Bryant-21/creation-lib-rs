//! Head gear (hats, helmets, masks: shapes weighted to the head alone) over the heads converted NPCs wear.
//! The retarget never conforms head-only shapes, and head gear is placed by one fixed frame per source game fitted to FO4's
//! base heads, so a hat cuts into any wider head. `head_envelope.json` gives, per base head vertex, how far out along its
//! normal 99% of the converted NPC heads reach (`firm`) and 75% (`soft`). Gear that clears the firm envelope with a small
//! uniform scale about a point under the head (or a lift) moves whole; other gear (cloth caps, bandanas, hoods) is pushed
//! out of the soft envelope as cloth is pushed off the body.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::body_conform::{self, ReferenceSurface};
use super::{BindMatrix, SkinnedShape, add, cross, dot, length, point, scale, set_point, skinned_shapes, sub, triangles, vertex_views};
use crate::model::{NifFile, NifValue};

const CLEARANCE: f64 = 0.2;
/// Gear is moved whole only while that grows it at most this much (a hat a size up). Past it a scale shows (a bandana 12%
/// bigger, a beret 7%), so the gear is pushed out of the soft envelope like cloth instead.
const RIGID_SCALE: f64 = 1.05;
/// Gear with a point this far inside the firm envelope has inner parts by design (a full helmet's face, a crown plug, a wig's
/// cap) and stays as placed: across the FO3 and FNV head-slot models, the deepest cut is either at most 0.85 or between 1.4 and 5.6.
const INNER: f64 = 1.1;
const PIVOT_STEP: f64 = 2.0;
const PIVOT_STEPS: usize = 30;
/// A pivot must lie this far behind a point's envelope normal to push it out.
const MIN_REACH: f64 = 0.05;
/// Refits after each move: the nearest envelope point changes as the gear moves.
const ROUNDS: usize = 4;

#[derive(serde::Deserialize)]
struct Envelope {
    vertices: usize,
    firm: Vec<f64>,
    soft: Vec<f64>,
}

fn envelopes() -> &'static HashMap<String, Envelope> {
    static TABLE: OnceLock<HashMap<String, Envelope>> = OnceLock::new();
    TABLE.get_or_init(|| serde_json::from_str(include_str!("head_envelope.json")).expect("head_envelope.json"))
}

pub(super) struct HeadEnvelope {
    firm: ReferenceSurface,
    soft: ReferenceSurface,
    centre: [f64; 3],
}

impl HeadEnvelope {
    /// `head`: the base head and its rear, as the outfit conform reads them; `None` when no table row is for the
    /// base head (its vertex count).
    pub(super) fn new(head: &[&NifFile], worlds: &HashMap<String, BindMatrix>) -> Option<Self> {
        let surface = |soft: bool| {
            let (index, grown) = grown_head(head, soft)?;
            let meshes: Vec<&NifFile> = head.iter().enumerate().map(|(i, mesh)| if i == index { &grown } else { *mesh }).collect();
            Some(ReferenceSurface::new(&meshes, worlds))
        };
        let firm = surface(false)?;
        let centre = firm.centre();
        Some(Self { firm, soft: surface(true)?, centre })
    }
}

fn grown_head(head: &[&NifFile], soft: bool) -> Option<(usize, NifFile)> {
    let (index, shape, envelope) = head.iter().enumerate().find_map(|(index, mesh)| {
        skinned_shapes(mesh).into_iter().find_map(|shape| {
            let count = vertex_views(mesh, shape.shape).len();
            envelopes().values().find(|envelope| envelope.vertices == count).map(|envelope| (index, shape, envelope))
        })
    })?;
    let mut grown = head[index].clone();
    let positions: Vec<[f64; 3]> = vertex_views(&grown, shape.shape).iter().map(|v| v.position).collect();
    let normals = outward_normals(&positions, &triangles(&grown.blocks[shape.shape]));
    let offsets = if soft { &envelope.soft } else { &envelope.firm };
    if let Some(NifValue::Array(vertices)) = grown.blocks[shape.shape].fields.get_mut("Vertex Data") {
        for ((vertex, p), (n, offset)) in vertices.iter_mut().zip(&positions).zip(normals.iter().zip(offsets)) {
            if let NifValue::Struct(fields) = vertex
                && let Some(value) = fields.get_mut("Vertex")
            {
                set_point(value, add(*p, scale(*n, *offset)));
            }
        }
    }
    Some((index, grown))
}

/// Area-weighted vertex normals, seam copies sharing one, turned outward over the whole shell: the normals the
/// envelope's offsets were measured along.
fn outward_normals(positions: &[[f64; 3]], tris: &[[usize; 3]]) -> Vec<[f64; 3]> {
    let key = |p: [f64; 3]| p.map(|c| (c * 1000.0).round() as i64);
    let centroid = scale(positions.iter().fold([0.0; 3], |acc, p| add(acc, *p)), 1.0 / positions.len().max(1) as f64);
    let mut summed: HashMap<[i64; 3], [f64; 3]> = HashMap::new();
    let mut volume = 0.0;
    for t in tris {
        let [a, b, c] = t.map(|v| positions.get(v).copied().unwrap_or_default());
        let n = cross(sub(b, a), sub(c, a));
        volume += dot(sub(a, centroid), n);
        for &v in t {
            if let Some(&p) = positions.get(v) {
                let sum = summed.entry(key(p)).or_default();
                *sum = add(*sum, n);
            }
        }
    }
    positions
        .iter()
        .map(|&p| {
            let n = summed.get(&key(p)).copied().unwrap_or_default();
            scale(n, volume.signum() / length(n).max(1e-12))
        })
        .collect()
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct HeadGearFit {
    pub vertices: usize,
    /// Rigid gear's uniform scale and how far its furthest-moved point went; `None` for gear pushed out like cloth.
    pub rigid: Option<(f64, f64)>,
}

fn gear_points(nif: &NifFile, shapes: &[SkinnedShape]) -> Vec<([f64; 3], Option<[f64; 3]>)> {
    shapes
        .iter()
        .flat_map(|shape| match nif.blocks[shape.shape].get_field("Vertex Data") {
            Some(NifValue::Array(vertices)) => vertices
                .iter()
                .filter_map(|vertex| match vertex {
                    NifValue::Struct(fields) => Some((point(fields.get("Vertex")?)?, fields.get("Normal").and_then(point))),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

pub(super) fn fit(nif: &mut NifFile, shapes: &[SkinnedShape], envelope: &HeadEnvelope) -> HeadGearFit {
    let points = gear_points(nif, shapes);
    let placed: Vec<[f64; 3]> = points.iter().map(|(p, _)| *p).collect();
    let firm = cuts(&placed, &points, &envelope.firm, CLEARANCE);
    if firm.is_empty() || firm.iter().any(|(_, need, _)| *need > CLEARANCE + INNER) {
        return HeadGearFit::default();
    }
    let Some((s, t)) = rigid_fit(&points, envelope) else {
        // A deep point's nearest soft triangle can be across an eye or mouth opening: it stays, as inner parts do.
        let mut pushes = cuts(&placed, &points, &envelope.soft, body_conform::HEAD_CLEARANCE);
        pushes.retain(|(_, need, _)| *need <= body_conform::HEAD_CLEARANCE + INNER);
        return HeadGearFit { vertices: body_conform::spread_pushes(nif, shapes, &pushes), rigid: None };
    };
    let furthest = placed.iter().map(|p| length(sub(add(scale(*p, s), t), *p))).fold(0.0, f64::max);
    let mut moved = 0;
    for shape in shapes {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices.iter_mut() {
            if let NifValue::Struct(fields) = vertex
                && let Some(value) = fields.get_mut("Vertex")
                && let Some(p) = point(value)
            {
                set_point(value, add(scale(p, s), t));
                moved += 1;
            }
        }
    }
    HeadGearFit { vertices: moved, rigid: Some((s, furthest)) }
}

/// Each of `placed` (the gear's points as moved so far; `points` gives their normals) closer than `clearance` outside
/// `surface`: its position, how far out it must move and the surface normal. A lining faces the head: it is hidden
/// inside the shell whatever it cuts.
fn cuts(placed: &[[f64; 3]], points: &[([f64; 3], Option<[f64; 3]>)], surface: &ReferenceSurface, clearance: f64) -> Vec<([f64; 3], f64, [f64; 3])> {
    placed
        .iter()
        .zip(points)
        .filter_map(|(&p, &(_, normal))| {
            let (along, n) = surface.offset(p)?;
            (along < clearance - 1e-3 && normal.is_none_or(|g| dot(g, n) > 0.0)).then_some((p, clearance - along, n))
        })
        .collect()
}

/// The uniform scale `s` and translation `t` (`p -> s p + t`) that bring every outward-facing point `CLEARANCE` off the
/// firm envelope with the least movement of any point: a scale about a point below the head centre (the lower the
/// point, the more the scale lifts) or a lift alone. `None` when no such fit stays within `RIGID_SCALE`.
fn rigid_fit(points: &[([f64; 3], Option<[f64; 3]>)], envelope: &HeadEnvelope) -> Option<(f64, [f64; 3])> {
    let mut placed: Vec<[f64; 3]> = points.iter().map(|(p, _)| *p).collect();
    let (mut total_s, mut total_t) = (1.0, [0.0; 3]);
    for _ in 0..ROUNDS {
        let needs = cuts(&placed, points, &envelope.firm, CLEARANCE);
        if needs.is_empty() {
            break;
        }
        let spread = |s: f64, t: [f64; 3]| placed.iter().map(|&p| length(sub(add(scale(p, s), t), p))).fold(0.0, f64::max);
        let mut fits: Vec<(f64, [f64; 3])> = Vec::new();
        if needs.iter().all(|(.., n)| n[2] > MIN_REACH) {
            fits.push((1.0, [0.0, 0.0, needs.iter().map(|(_, need, n)| need / n[2]).fold(0.0, f64::max)]));
        }
        for k in 0..=PIVOT_STEPS {
            let pivot = [envelope.centre[0], envelope.centre[1], envelope.centre[2] - k as f64 * PIVOT_STEP];
            let s = needs.iter().try_fold(1.0f64, |s, (p, need, n)| {
                let reach = dot(sub(*p, pivot), *n);
                (reach > MIN_REACH).then(|| s.max(1.0 + need / reach))
            });
            if let Some(s) = s {
                fits.push((s, scale(pivot, 1.0 - s)));
            }
        }
        let (s, t) = fits.into_iter().map(|(s, t)| (spread(s, t), s, t)).min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, s, t)| (s, t))?;
        placed.iter_mut().for_each(|p| *p = add(scale(*p, s), t));
        (total_s, total_t) = (s * total_s, add(scale(total_t, s), t));
    }
    (total_s <= RIGID_SCALE).then_some((total_s, total_t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sphere(radius: f64) -> ReferenceSurface {
        const LAT: usize = 24;
        const LON: usize = 48;
        let mut points = vec![[0.0, 0.0, radius]];
        for i in 1..LAT {
            let (sin_t, cos_t) = (i as f64 * std::f64::consts::PI / LAT as f64).sin_cos();
            for j in 0..LON {
                let (sin_p, cos_p) = (j as f64 * std::f64::consts::TAU / LON as f64).sin_cos();
                points.push([radius * sin_t * cos_p, radius * sin_t * sin_p, radius * cos_t]);
            }
        }
        points.push([0.0, 0.0, -radius]);
        let (ring, bottom) = (|i: usize, j: usize| 1 + (i - 1) * LON + j % LON, points.len() - 1);
        let mut tris: Vec<[usize; 3]> = (0..LON).map(|j| [0, ring(1, j), ring(1, j + 1)]).collect();
        for i in 1..LAT - 1 {
            for j in 0..LON {
                tris.push([ring(i, j), ring(i + 1, j), ring(i + 1, j + 1)]);
                tris.push([ring(i, j), ring(i + 1, j + 1), ring(i, j + 1)]);
            }
        }
        tris.extend((0..LON).map(|j| [bottom, ring(LAT - 1, j + 1), ring(LAT - 1, j)]));
        ReferenceSurface::from_triangles(&points, &tris)
    }

    fn band(sunk: f64) -> (NifFile, Vec<SkinnedShape>) {
        let (z, radius) = (3.0, (100.0f64 - 9.0).sqrt() - sunk);
        let mut nif = NifFile::new("fo4");
        let id = nif.add_block("BSTriShape", None);
        let vertices = (0..16)
            .map(|k| (k as f64 * std::f64::consts::TAU / 16.0).sin_cos())
            .map(|(s, c)| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3([(radius * c) as f32, (radius * s) as f32, z as f32]))].into_iter().collect()))
            .collect();
        nif.blocks[id].set_field("Vertex Data", NifValue::Array(vertices));
        (nif, vec![SkinnedShape { shape: id, bones: Vec::new() }])
    }

    #[test]
    fn gear_a_little_inside_the_envelope_is_moved_whole_and_deep_gear_stays() {
        let firm = sphere(10.0);
        let envelope = HeadEnvelope { centre: firm.centre(), firm, soft: sphere(9.8) };

        let (mut nif, shapes) = band(0.1);
        let moved = fit(&mut nif, &shapes, &envelope);
        let (s, _) = moved.rigid.expect("a hat a size up is moved whole");
        assert!(moved.vertices == 16 && s > 1.0 && s <= RIGID_SCALE, "{moved:?}");
        let placed: Vec<[f64; 3]> = gear_points(&nif, &shapes).into_iter().map(|(p, _)| p).collect();
        assert!(placed.iter().all(|p| (p[2] - placed[0][2]).abs() < 1e-4), "the brim stays level");
        assert!(placed.iter().all(|&p| envelope.firm.offset(p).is_some_and(|(along, _)| along >= CLEARANCE - 0.01)), "it clears the firm envelope");

        let (mut nif, shapes) = band(2.0);
        assert_eq!(fit(&mut nif, &shapes, &envelope), HeadGearFit::default(), "inner parts stay as placed");
    }

}
