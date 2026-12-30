//! Loose pieces of one model for B21_DestructibleWorld: the mod's `tools/build_pieces.py` in Rust, so a
//! conversion regen can cut its own game's meshes. [`cut`] returns the piece model and its `runtime.json`
//! entry. Static collections (`scols.json`) stay with the Python tool, since only vanilla has them.

mod nif;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use havok_native::collision::compressed_mesh::{BuildOptions, ContactMaterial};
use havok_native::collision::multi_body::{BodyMeta, build_fo4_multi_body_collision};
use havok_native::collision::{CompoundChild, CompoundChildKind, MultiBodyShape, SourceMassDistribution, SourcePhysicsSystemContext};
use havok_native::geometry::KdTree;
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember};
use serde::Deserialize;
use serde_json::{Value, json};

use nif::{Nif, SHAPES, Shape, Writer};

pub(crate) type V = [f64; 3];
type Tri = [V; 3];
/// Row vectors (`p @ m`), translation in the last row, as numpy holds them in the Python tool.
pub(crate) type M4 = [[f64; 4]; 4];

/// Metres in a game unit.
const UNIT: f64 = 1.0 / 69.99125;
const HAVOK_SCALE: f32 = 69.99125;
const FRICTION: f32 = 0.6;
const RESTITUTION: f32 = 0.2;
const DAMPING: [f32; 2] = [0.1, 0.25];
const CONVEX_RADIUS: f32 = 0.01;
// Vanilla's sawhorse planks use the linked layer, so nailed pieces with overlapping hulls don't burst apart.
// Sandbags carry the bare layer and pile up.
const LINKED: u32 = 0x8004;
const LOOSE: u32 = 0x0004;
const GENERIC_MATERIAL: u32 = 0x0640_03D4;
const CLUTTER: u8 = 4;
/// Dynamic from the start (vanilla's destructibles hold still until a stage frees them).
const LOOSE_BODY_FLAGS: i64 = 0x80;
/// The only layer the game merges into a cell's combined collision.
const STATIC_LAYER: u32 = 1;
/// Trigger, non-collidable, actor zones, navcut.
const UNFELT_LAYERS: [u32; 5] = [12, 15, 22, 47, 49];
const BODY_DYNAMIC: u32 = 0x80;
/// Vanilla's for dynamic bodies on child nodes.
const BSX_ONE: u32 = 202;
const BSX_MANY: u32 = 74;
/// Minimum hull thickness, so a sheet neither tunnels nor has zero volume.
const MIN_THICKNESS: f64 = 2.0;
const MAX_HULL_POINTS: usize = 32;
/// A loose part no longer than this is hardware: it stays on what it is fixed to.
const TINY: f64 = 12.0;
/// A tree's hull starts this far over its foot: one that reached into the ground would leap out of it.
const ROOTS: f64 = 20.0;

#[derive(Clone, Debug, Deserialize)]
pub struct Class {
    pub pieces: String,
    pub max_pieces: usize,
    pub mass: [f64; 2],
    pub density: f64,
    pub material: String,
    #[serde(default)]
    pub topples: bool,
    #[serde(default)]
    pub flattens: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Row {
    pub class: String,
    #[serde(default)]
    pub pieces: Option<String>,
    #[serde(default)]
    pub max_pieces: Option<usize>,
    #[serde(default)]
    pub mass: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Piece {
    pub triangles: usize,
    pub mass: f64,
    pub hulls: usize,
    pub material: u32,
    pub size: V,
}

pub struct Cut {
    pub bytes: Vec<u8>,
    /// The source's root node name, which the record's EditorID is made from.
    pub name: String,
    pub bounds: [i64; 6],
    /// The model's `runtime.json` entry but its `mstt`.
    pub runtime: Value,
    pub pieces: Vec<Piece>,
    pub notes: Vec<String>,
}

fn material_name(material: &str) -> &'static str {
    match material {
        "metal" => "MaterialMetalSign",
        "wood" => "MaterialWoodBoard",
        "stone" => "Concrete",
        "cloth" => "Sandbag",
        "plastic" => "MaterialPlasticBin",
        "rubber" => "MaterialRubberTire",
        "plant" => "MaterialGroundGrassBush",
        _ => "MaterialMetalSign",
    }
}

/// The game's: CRC-32 of the lower-case name, without the usual inversions.
pub fn material_crc(name: &str) -> u32 {
    let mut crc = 0u32;
    for byte in name.to_ascii_lowercase().bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc
}

pub(crate) fn eye() -> M4 {
    std::array::from_fn(|i| std::array::from_fn(|j| f64::from(u8::from(i == j))))
}

pub(crate) fn mul(a: &M4, b: &M4) -> M4 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

pub(crate) fn apply(m: &M4, p: V) -> V {
    std::array::from_fn(|j| p[0] * m[0][j] + p[1] * m[1][j] + p[2] * m[2][j] + m[3][j])
}

pub(crate) fn det3(m: &M4) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

pub(crate) fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: V, b: V) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn norm(a: V) -> f64 {
    dot(a, a).sqrt()
}

pub(crate) fn bounds(points: &[V]) -> (V, V) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}

fn ptp(points: &[V]) -> V {
    let (lo, hi) = bounds(points);
    sub(hi, lo)
}

fn mean(points: &[V]) -> V {
    let n = points.len().max(1) as f64;
    let s = points.iter().fold([0.0; 3], |a, p| [a[0] + p[0], a[1] + p[1], a[2] + p[2]]);
    s.map(|c| c / n)
}

/// numpy's `round(x, digits)`: halves to even.
fn round(x: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    // `+ 0.0` makes a -0.0 the 0.0 it equals, which `total_cmp` would tell apart.
    (x * k).round_ties_even() / k + 0.0
}

/// Eigenvalues (ascending) and unit eigenvectors (columns) of a symmetric 3x3 matrix, by Jacobi rotations.
fn eigh(mut a: [[f64; 3]; 3]) -> (V, [[f64; 3]; 3]) {
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..64 {
        let off = a[0][1].abs() + a[0][2].abs() + a[1][2].abs();
        if off < 1e-30 {
            break;
        }
        for (p, q) in [(0, 1), (0, 2), (1, 2)] {
            if a[p][q].abs() < 1e-300 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
            let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
            let t = if theta == 0.0 { 1.0 } else { t };
            let (c, s) = (1.0 / (t * t + 1.0).sqrt(), t / (t * t + 1.0).sqrt());
            for k in 0..3 {
                let (akp, akq) = (a[k][p], a[k][q]);
                a[k][p] = c * akp - s * akq;
                a[k][q] = s * akp + c * akq;
            }
            for k in 0..3 {
                let (apk, aqk) = (a[p][k], a[q][k]);
                a[p][k] = c * apk - s * aqk;
                a[q][k] = s * apk + c * aqk;
            }
            for row in &mut v {
                let (vp, vq) = (row[p], row[q]);
                row[p] = c * vp - s * vq;
                row[q] = s * vp + c * vq;
            }
        }
    }
    let mut order = [0, 1, 2];
    order.sort_by(|&i, &j| a[i][i].total_cmp(&a[j][j]));
    (order.map(|i| a[i][i]), std::array::from_fn(|r| order.map(|i| v[r][i])))
}

/// x, y, z, w of a rotation whose columns are `m`'s.
fn quaternion(m: [[f64; 3]; 3]) -> [f64; 4] {
    let q = glam::DQuat::from_mat3(&glam::DMat3::from_cols_array_2d(&std::array::from_fn(|c| std::array::from_fn(|r| m[r][c]))));
    [q.x, q.y, q.z, q.w]
}

fn directions(count: usize) -> Vec<V> {
    let mut out: Vec<V> = (0..count)
        .map(|k| {
            let k = k as f64 + 0.5;
            let up = 1.0 - 2.0 * k / count as f64;
            let turn = std::f64::consts::PI * (1.0 + 5f64.sqrt()) * k;
            let flat = (1.0 - up * up).sqrt();
            [flat * turn.cos(), flat * turn.sin(), up]
        })
        .collect();
    out.extend([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [-1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]]);
    out
}

fn unique_rows(points: impl IntoIterator<Item = V>, digits: i32) -> Vec<V> {
    let mut rows: Vec<V> = points.into_iter().map(|p| p.map(|c| round(c, digits))).collect();
    rows.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])).then(a[2].total_cmp(&b[2])));
    rows.dedup();
    rows
}

fn extremes(points: &[V], ways: &[V]) -> BTreeSet<usize> {
    ways.iter().map(|w| (0..points.len()).fold(0, |best, i| if dot(points[i], *w) > dot(points[best], *w) { i } else { best })).collect()
}

/// The hull's outward triangles, indexing `points`; none for a flat or empty set. An incremental hull with conflict lists:
/// every round removes its apex from all of them, so it terminates (the toolkit's quickhull port can run away on dense meshes).
fn hull_faces(points: &[V]) -> Vec<[usize; 3]> {
    let candidates: Vec<usize> = outside_extremes(points).unwrap_or_else(|| (0..points.len()).collect());
    if candidates.len() < 4 {
        return Vec::new();
    }
    let (lo, hi) = bounds(&candidates.iter().map(|&i| points[i]).collect::<Vec<_>>());
    let eps = 1e-9 * norm(sub(hi, lo)).max(1.0);
    let cross = |u: V, v: V| [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
    let plane = |t: [usize; 3]| {
        let n = cross(sub(points[t[1]], points[t[0]]), sub(points[t[2]], points[t[0]]));
        let n = n.map(|c| c / norm(n).max(1e-300));
        (n, dot(n, points[t[0]]))
    };
    // The seed tetrahedron: the widest pair, the point farthest from their line, the one farthest from their plane.
    let ext: Vec<usize> = extremes(points, &directions(0)).into_iter().filter(|i| candidates.contains(i)).collect();
    let ext = if ext.len() >= 2 { ext } else { candidates.clone() };
    let mut pair = (ext[0], ext[1 % ext.len()]);
    for &a in &ext {
        for &b in &ext {
            if norm(sub(points[a], points[b])) > norm(sub(points[pair.0], points[pair.1])) {
                pair = (a, b);
            }
        }
    }
    let (a, b) = pair;
    let line = sub(points[b], points[a]);
    let c = *candidates.iter().max_by(|&&i, &&j| norm(cross(line, sub(points[i], points[a]))).total_cmp(&norm(cross(line, sub(points[j], points[a]))))).unwrap();
    if norm(cross(line, sub(points[c], points[a]))) <= eps * norm(line).max(eps) {
        return Vec::new();
    }
    let (n, d) = plane([a, b, c]);
    let e = *candidates.iter().max_by(|&&i, &&j| (dot(n, points[i]) - d).abs().total_cmp(&(dot(n, points[j]) - d).abs())).unwrap();
    if (dot(n, points[e]) - d).abs() <= eps {
        return Vec::new();
    }
    let seed = if dot(n, points[e]) - d > 0.0 { [[a, c, b], [a, b, e], [b, c, e], [c, a, e]] } else { [[a, b, c], [a, e, b], [b, e, c], [c, e, a]] };
    struct Face {
        v: [usize; 3],
        n: V,
        d: f64,
        alive: bool,
        outside: Vec<usize>,
    }
    let mut faces: Vec<Face> = Vec::new();
    let assign = |faces: &mut Vec<Face>, from: usize, pool: &[usize]| {
        for &p in pool {
            if let Some(f) = (from..faces.len()).find(|&f| faces[f].alive && dot(faces[f].n, points[p]) - faces[f].d > eps) {
                faces[f].outside.push(p);
            }
        }
    };
    for t in seed {
        let (n, d) = plane(t);
        faces.push(Face { v: t, n, d, alive: true, outside: Vec::new() });
    }
    let rest: Vec<usize> = candidates.iter().copied().filter(|i| ![a, b, c, e].contains(i)).collect();
    assign(&mut faces, 0, &rest);
    while let Some(f) = faces.iter().position(|face| face.alive && !face.outside.is_empty()) {
        let face = &faces[f];
        let apex = *face.outside.iter().max_by(|&&i, &&j| (dot(face.n, points[i]) - face.d).total_cmp(&(dot(face.n, points[j]) - face.d))).unwrap();
        let visible: Vec<usize> = (0..faces.len()).filter(|&g| faces[g].alive && (g == f || dot(faces[g].n, points[apex]) - faces[g].d > eps)).collect();
        let edges: std::collections::HashSet<(usize, usize)> = visible.iter().flat_map(|&g| { let v = faces[g].v; [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])] }).collect();
        let horizon: Vec<(usize, usize)> = visible
            .iter()
            .flat_map(|&g| { let v = faces[g].v; [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])] })
            .filter(|&(x, y)| !edges.contains(&(y, x)))
            .collect();
        let mut orphans = Vec::new();
        for &g in &visible {
            faces[g].alive = false;
            orphans.extend(std::mem::take(&mut faces[g].outside).into_iter().filter(|&p| p != apex));
        }
        let first = faces.len();
        for (x, y) in horizon {
            let (n, d) = plane([x, y, apex]);
            faces.push(Face { v: [x, y, apex], n, d, alive: true, outside: Vec::new() });
        }
        assign(&mut faces, first, &orphans);
    }
    faces.into_iter().filter(|face| face.alive).map(|face| face.v).collect()
}

/// The hull's vertex indices (sorted) and volume.
fn convex(points: &[V]) -> (Vec<usize>, f64) {
    let faces = hull_faces(points);
    let vertices: BTreeSet<usize> = faces.iter().flatten().copied().collect();
    let used: Vec<V> = vertices.iter().map(|&i| points[i]).collect();
    let inside = mean(&used);
    let volume = faces.iter().map(|t| tet_volume([points[t[0]], points[t[1]], points[t[2]]], inside)).sum();
    (vertices.into_iter().collect(), volume)
}

/// The points not strictly inside the hull of the extreme ones along [`WAYS`] (which cannot be hull
/// vertices), so the hull is built from a few hundred points rather than a dense mesh's thousands; none for
/// a small or flat set.
fn outside_extremes(points: &[V]) -> Option<Vec<usize>> {
    if points.len() < 256 {
        return None;
    }
    let extremes = WAYS.with(|ways| extremes(points, ways));
    let corners: Vec<V> = extremes.iter().map(|&i| points[i]).collect();
    let faces = hull_faces(&corners);
    if faces.len() < 4 {
        return None;
    }
    let centre = mean(&corners);
    let planes: Vec<(V, f64)> = faces
        .iter()
        .map(|t| {
            let (a, b, c) = (corners[t[0]], corners[t[1]], corners[t[2]]);
            let (u, v) = (sub(b, a), sub(c, a));
            let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
            let n = n.map(|c| c / norm(n).max(1e-300));
            let n = if dot(n, sub(a, centre)) < 0.0 { n.map(|c| -c) } else { n };
            (n, dot(n, a))
        })
        .collect();
    // Inside by more than this is inside whatever rounding the hull of all points sees.
    const MARGIN: f64 = 1e-6;
    Some((0..points.len()).filter(|&i| extremes.contains(&i) || planes.iter().any(|(n, d)| dot(*n, points[i]) - d > -MARGIN)).collect())
}

fn tet_volume(corners: Tri, inside: V) -> f64 {
    let [a, b, c] = corners.map(|p| sub(p, inside));
    (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0]) + a[2] * (b[0] * c[1] - b[1] * c[0])).abs() / 6.0
}

/// The points' convex hull as at most `MAX_HULL_POINTS` points, at least `MIN_THICKNESS` through: (points, volume).
fn hull(points: &[V]) -> (Vec<V>, f64) {
    let mut points = unique_rows(points.iter().copied(), 3);
    let middle = mean(&points);
    let mut covariance = [[0.0; 3]; 3];
    for p in &points {
        let d = sub(*p, middle);
        for i in 0..3 {
            for j in 0..3 {
                covariance[i][j] += d[i] * d[j];
            }
        }
    }
    let (_, vectors) = eigh(covariance);
    // numpy's SVD rows: the widest spread first.
    for column in [2, 1, 0] {
        let axis: V = std::array::from_fn(|r| vectors[r][column]);
        let along: Vec<f64> = points.iter().map(|p| dot(*p, axis)).collect();
        let (lo, hi) = along.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &a| (lo.min(a), hi.max(a)));
        if hi - lo < MIN_THICKNESS {
            let level: Vec<V> = points.iter().zip(&along).map(|(p, a)| std::array::from_fn(|k| p[k] + ((lo + hi) / 2.0 - a) * axis[k])).collect();
            let half = MIN_THICKNESS / 2.0;
            points = level.iter().map(|p| std::array::from_fn(|k| p[k] - axis[k] * half)).chain(level.iter().map(|p| std::array::from_fn(|k| p[k] + axis[k] * half))).collect();
        }
    }
    let (vertices, volume) = convex(&points);
    let mut points: Vec<V> = if vertices.is_empty() { points } else { vertices.iter().map(|&i| points[i]).collect() };
    if points.len() <= MAX_HULL_POINTS {
        return (points, volume);
    }
    let picked: BTreeSet<usize> = WAYS.with(|ways| {
        ways.iter()
            .map(|w| {
                let mut best = 0;
                for (i, p) in points.iter().enumerate() {
                    if dot(*p, *w) > dot(points[best], *w) {
                        best = i;
                    }
                }
                best
            })
            .collect()
    });
    points = picked.into_iter().map(|i| points[i]).collect();
    let volume = convex(&points).1;
    (points, volume)
}

thread_local! {
    static WAYS: Vec<V> = directions(MAX_HULL_POINTS - 6);
}

struct Body {
    hulls: Vec<Vec<V>>,
    volume: f64,
    centre: V,
    moments: V,
    axes: [f64; 4],
    mass: f64,
    material: u32,
}

fn weigh(hulls: Vec<Vec<V>>) -> Body {
    let (mut volume, mut moment, mut second) = (0.0, [0.0; 3], [[0.0; 3]; 3]);
    for points in &hulls {
        let simplices = hull_faces(points);
        let inside = mean(points);
        for t in simplices {
            let corners = [points[t[0]], points[t[1]], points[t[2]]];
            let v = tet_volume(corners, inside);
            let tet = [corners[0], corners[1], corners[2], inside];
            let total: V = std::array::from_fn(|k| tet.iter().map(|p| p[k]).sum());
            volume += v;
            for k in 0..3 {
                moment[k] += v * total[k] / 4.0;
            }
            for i in 0..3 {
                for j in 0..3 {
                    let tt: f64 = tet.iter().map(|p| p[i] * p[j]).sum();
                    second[i][j] += v / 20.0 * (tt + total[i] * total[j]);
                }
            }
        }
    }
    let volume = volume.max(1e-9);
    let centre = moment.map(|m| m / volume);
    let second: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| second[i][j] / volume - centre[i] * centre[j]));
    let trace = second[0][0] + second[1][1] + second[2][2];
    let inertia = std::array::from_fn(|i| std::array::from_fn(|j| if i == j { trace } else { 0.0 } - second[i][j]));
    let (moments, mut axes) = eigh(inertia);
    let det = axes[0][0] * (axes[1][1] * axes[2][2] - axes[1][2] * axes[2][1]) - axes[0][1] * (axes[1][0] * axes[2][2] - axes[1][2] * axes[2][0])
        + axes[0][2] * (axes[1][0] * axes[2][1] - axes[1][1] * axes[2][0]);
    if det < 0.0 {
        for row in &mut axes {
            row[0] = -row[0];
        }
    }
    Body { hulls, volume, centre, moments, axes: quaternion(axes), mass: 0.0, material: 0 }
}

fn clip(tris: &[Tri], axis: usize, at: f64) -> (Vec<Tri>, Vec<Tri>) {
    let (mut below, mut above) = (Vec::new(), Vec::new());
    let mut split = Vec::new();
    for t in tris {
        let s = t.map(|p| p[axis] - at);
        if s.iter().all(|&v| v <= 0.0) {
            below.push(*t);
        } else if s.iter().all(|&v| v >= 0.0) {
            above.push(*t);
        } else if s.iter().any(|&v| v < 0.0) {
            split.push((*t, s));
        }
    }
    for (t, s) in split {
        let (mut low, mut high) = (Vec::new(), Vec::new());
        for i in 0..3 {
            let j = (i + 1) % 3;
            if s[i] <= 0.0 {
                low.push(t[i]);
            }
            if s[i] >= 0.0 {
                high.push(t[i]);
            }
            if s[i] * s[j] < 0.0 {
                let f = s[i] / (s[i] - s[j]);
                let cut: V = std::array::from_fn(|k| t[i][k] + (t[j][k] - t[i][k]) * f);
                low.push(cut);
                high.push(cut);
            }
        }
        for (polygon, out) in [(low, &mut below), (high, &mut above)] {
            for k in 1..polygon.len().saturating_sub(1) {
                out.push([polygon[0], polygon[k], polygon[k + 1]]);
            }
        }
    }
    (below, above)
}

fn points_of(tris: &[Tri]) -> Vec<V> {
    tris.iter().flatten().copied().collect()
}

fn box_volume(tris: &[Tri]) -> f64 {
    ptp(&points_of(tris)).iter().map(|&e| e.max(MIN_THICKNESS)).product()
}

fn hull_volume(tris: &[Tri]) -> f64 {
    hull(&points_of(tris)).1
}

type Halves = Option<[(Vec<Tri>, f64); 2]>;

/// Axis cuts, the best first, until `most` cells or no cut saves `gain` of the whole.
fn decompose(tris: Vec<Tri>, cost: fn(&[Tri]) -> f64, most: usize, gain: f64) -> Vec<Vec<Tri>> {
    let cut = |cell: &[Tri], cell_cost: f64| -> (f64, Halves) {
        let points = points_of(cell);
        let mut found: (f64, Halves) = (0.0, None);
        for axis in 0..3 {
            let mut values: Vec<f64> = points.iter().map(|p| round(p[axis], 1)).collect();
            values.sort_by(f64::total_cmp);
            values.dedup();
            let (lo, hi) = (values[0], values[values.len() - 1]);
            if hi - lo < 4.0 {
                continue;
            }
            let step = (hi - lo) / 9.0;
            let mut candidates: Vec<f64> = (1..9).map(|i| i as f64 * step + lo).collect();
            // A part starts or ends where its vertices are: the widest gaps' edges are the likely cuts.
            let mut gaps: Vec<usize> = (0..values.len() - 1).collect();
            gaps.sort_by(|&a, &b| (values[b + 1] - values[b]).total_cmp(&(values[a + 1] - values[a])));
            for &g in gaps.iter().take(4) {
                candidates.extend([values[g], values[g + 1]]);
            }
            candidates.sort_by(f64::total_cmp);
            candidates.dedup();
            for at in candidates {
                if !(lo + 1.0 < at && at < hi - 1.0) {
                    continue;
                }
                let (below, above) = clip(cell, axis, at);
                if below.is_empty() || above.is_empty() {
                    continue;
                }
                let (a, b) = (cost(&below), cost(&above));
                if cell_cost - (a + b) > found.0 {
                    found = (cell_cost - (a + b), Some([(below, a), (above, b)]));
                }
            }
        }
        found
    };
    let first = cost(&tris);
    let whole = first;
    let mut cells: Vec<(Vec<Tri>, f64, Option<(f64, Halves)>)> = vec![(tris, first, None)];
    while cells.len() < most {
        for cell in &mut cells {
            if cell.2.is_none() {
                cell.2 = Some(cut(&cell.0, cell.1));
            }
        }
        let mut k = 0;
        for i in 1..cells.len() {
            if cells[i].2.as_ref().unwrap().0 > cells[k].2.as_ref().unwrap().0 {
                k = i;
            }
        }
        let total: f64 = cells.iter().map(|c| c.1).sum();
        let saved = cells[k].2.as_ref().unwrap().0;
        if cells[k].2.as_ref().unwrap().1.is_none() || saved < (0.015 * whole).max(gain * total) {
            break;
        }
        let [(a, ca), (b, cb)] = cells[k].2.take().unwrap().1.unwrap();
        cells.splice(k..=k, [(a, ca, None), (b, cb, None)]);
    }
    cells.into_iter().map(|c| c.0).collect()
}

/// Points spread over triangles, for how near two parts are: a plank's eight corners alone say little.
fn surface(tris: &[Tri]) -> Vec<V> {
    const STEP: f64 = 6.0;
    let mut out = points_of(tris);
    for t in tris {
        let longest = norm(sub(t[1], t[0])).max(norm(sub(t[2], t[0]))).max(norm(sub(t[2], t[1])));
        let n = ((longest / STEP).floor() as usize).min(40);
        if n == 0 {
            continue;
        }
        for j in 0..=n {
            for i in 0..=n - j {
                let (a, b) = (i as f64 / n as f64, j as f64 / n as f64);
                out.push(std::array::from_fn(|k| t[0][k] * (1.0 - a - b) + t[1][k] * a + t[2][k] * b));
            }
        }
    }
    out
}

fn is_node(kind: &str) -> bool {
    kind.contains("Node")
}

fn is_shape(kind: &str) -> bool {
    SHAPES.contains(&kind)
}

fn node_places(nif: &Nif) -> Result<HashMap<usize, M4>, String> {
    let mut places = HashMap::new();
    let mut stack = vec![(nif.roots[0], eye())];
    while let Some((b, world)) = stack.pop() {
        if places.insert(b, world).is_some() {
            continue;
        }
        if is_node(&nif.types[b]) {
            for child in nif.children(b)? {
                if is_shape(&nif.types[child]) || is_node(&nif.types[child]) {
                    stack.push((child, mul(&nif.object(child)?.0.local, &world)));
                }
            }
        }
    }
    Ok(places)
}

fn drawn_shapes(nif: &Nif, worlds: &HashMap<usize, M4>) -> Result<(Vec<Shape>, Vec<String>), String> {
    let (mut shapes, mut notes) = (Vec::new(), Vec::new());
    let mut stack: Vec<usize> = nif.children(nif.roots[0])?.into_iter().rev().collect();
    let mut seen = BTreeSet::new();
    while let Some(b) = stack.pop() {
        if !seen.insert(b) {
            continue;
        }
        let kind = &nif.types[b];
        if !is_shape(kind) && !is_node(kind) {
            if kind != "NiPointLight" && kind != "NiSpotLight" {
                notes.push(format!("{kind} left out"));
            }
            continue;
        }
        let (object, _) = nif.object(b)?;
        let name = object.name.to_ascii_lowercase();
        if object.flags & 1 != 0 || name.starts_with(b"editormarker") || name.starts_with(b"visibilityeditormarker") {
            continue;
        }
        if !is_shape(kind) {
            stack.extend(nif.children(b)?.into_iter().rev());
            continue;
        }
        let mut shape = nif.shape(b)?;
        shape.world = worlds.get(&b).copied().unwrap_or_else(eye);
        if shape.skin >= 0 && !nif::unskin(nif, &mut shape, worlds)? {
            notes.push(format!("skinned {} left out", String::from_utf8_lossy(&shape.name)));
        } else if !shape.tris.is_empty() && !shape.shader_type.is_empty() {
            shape.place(shape.world);
            shapes.push(shape);
        }
    }
    Ok((shapes, notes))
}

struct SourceBody {
    layer: u32,
    flags: u32,
    triangles: Vec<Tri>,
}

fn number(members: &[HkxMember], name: &str) -> Option<u32> {
    match members.iter().find(|m| m.name == name)?.value {
        HkxValue::U32(v) => Some(v),
        HkxValue::I32(v) => Some(v as u32),
        _ => None,
    }
}

/// A physics system's materials (CRCs, most used first) and its bodies, triangles in the frame of their node.
fn source_system(blob: &[u8]) -> Result<(Vec<u32>, Vec<SourceBody>), String> {
    let file = HkxFile::read(blob).map_err(|e| e.to_string())?;
    let system = file.objects().iter().find(|o| o.class_name == "hknpPhysicsSystemData").ok_or("no physics system")?;
    let Some(HkxValue::Array(infos)) = system.members.iter().find(|m| m.name == "bodyCinfos").map(|m| &m.value) else {
        return Err("no bodies".into());
    };
    let context = SourcePhysicsSystemContext::new(blob);
    let mut bodies = Vec::new();
    for (id, info) in infos.iter().enumerate() {
        let members = info.as_object_members().ok_or("body")?;
        let triangles = context
            .preview_meshes(HAVOK_SCALE, id)
            .map_err(|e| e.to_string())?
            .iter()
            .flat_map(|mesh| mesh.triangles.iter().map(|t| t.map(|v| mesh.vertices[v as usize].map(f64::from))))
            .collect();
        bodies.push(SourceBody {
            layer: number(members, "collisionFilterInfo").ok_or("layer")? & 0x7F,
            flags: number(members, "flags").ok_or("flags")?,
            triangles,
        });
    }
    let mut counted: Vec<(u32, usize)> = Vec::new();
    for object in file.objects().iter().filter(|object| object.class_name.ends_with("Shape")) {
        let Some(HkxValue::U64(tag)) = object.members.iter().find(|m| m.name == "userData").map(|m| &m.value) else { continue };
        match counted.iter_mut().find(|(crc, _)| *crc == *tag as u32) {
            Some((_, count)) => *count += 1,
            None if *tag != 0 => counted.push((*tag as u32, 1)),
            None => {}
        }
    }
    counted.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    Ok((counted.into_iter().map(|(crc, _)| crc).collect(), bodies))
}

/// The model's own collision: its materials, its bodies' layers and, in the model's frame, the triangles of each body
/// that stops things (with whether it is static).
fn source_collision(nif: &Nif, places: &HashMap<usize, M4>) -> Result<(Vec<u32>, Vec<u32>, Vec<(bool, Vec<Tri>)>), String> {
    let mut systems: BTreeMap<usize, Vec<SourceBody>> = BTreeMap::new();
    let (mut materials, mut layers, mut bodies) = (Vec::new(), Vec::new(), Vec::new());
    for (b, kind) in nif.types.iter().enumerate() {
        if kind != "bhkNPCollisionObject" {
            continue;
        }
        let mut r = nif::Reader::new(&nif.blocks[b], 0);
        let (node, _, system, body) = (r.i32()?, r.u16()?, r.i32()?, r.u32()? as usize);
        let Some(system) = usize::try_from(system).ok().filter(|&s| s < nif.blocks.len()) else { continue };
        if !systems.contains_key(&system) {
            let blob = nif.blocks[system].get(4..).ok_or("empty physics system")?;
            let (found, parsed) = source_system(blob)?;
            materials.extend(found.into_iter().filter(|&crc| crc != GENERIC_MATERIAL));
            systems.insert(system, parsed);
        }
        let found = &systems[&system];
        let Some(source) = found.get(body) else { continue };
        layers.push(source.layer);
        let place = usize::try_from(node).ok().and_then(|n| places.get(&n));
        let Some(world) = place else { continue };
        if UNFELT_LAYERS.contains(&source.layer) || source.triangles.is_empty() {
            continue;
        }
        let tris = source.triangles.iter().map(|t| t.map(|p| apply(world, p))).collect();
        bodies.push((source.flags & BODY_DYNAMIC == 0, tris));
    }
    Ok((materials, layers, bodies))
}

type Rows = Vec<(usize, usize)>;

/// (shape, triangle) pairs of each part connected through shared vertex positions, whichever shapes it spans.
fn components(shapes: &[&Shape]) -> Vec<Rows> {
    let points: Vec<V> = shapes.iter().flat_map(|s| s.points.iter().copied()).collect();
    let welded = unique_rows(points.iter().copied(), 1);
    let weld: Vec<usize> = points
        .iter()
        .map(|p| {
            let key = p.map(|c| round(c, 1));
            welded.binary_search_by(|w| w[0].total_cmp(&key[0]).then(w[1].total_cmp(&key[1])).then(w[2].total_cmp(&key[2]))).unwrap()
        })
        .collect();
    let mut parent: Vec<usize> = (0..welded.len()).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let (mut edges, mut owner, mut base) = (Vec::new(), Vec::new(), 0);
    for (k, s) in shapes.iter().enumerate() {
        for (t, tri) in s.tris.iter().enumerate() {
            let e = tri.map(|v| weld[v + base]);
            edges.push(e);
            owner.push((k, t));
            for other in [e[1], e[2]] {
                let (a, b) = (find(&mut parent, e[0]), find(&mut parent, other));
                parent[a.max(b)] = a.min(b);
            }
        }
        base += s.vertices();
    }
    // scipy numbers components by their first node.
    let mut label = vec![usize::MAX; welded.len()];
    let mut next = 0;
    for node in 0..welded.len() {
        let root = find(&mut parent, node);
        if label[root] == usize::MAX {
            label[root] = next;
            next += 1;
        }
        label[node] = label[root];
    }
    let mut parts: BTreeMap<usize, Rows> = BTreeMap::new();
    for (e, row) in edges.iter().zip(owner) {
        parts.entry(label[e[0]]).or_default().push(row);
    }
    parts.into_values().collect()
}

fn geometry(shapes: &[Shape], piece: &[(usize, usize)]) -> Vec<Tri> {
    let kinds: BTreeSet<usize> = piece.iter().map(|r| r.0).collect();
    let mut out = Vec::new();
    for k in kinds {
        for &(_, t) in piece.iter().filter(|r| r.0 == k) {
            out.push(shapes[k].tris[t].map(|v| shapes[k].points[v]));
        }
    }
    out
}

fn nearest(tree: &KdTree, cloud: &[V], query: V) -> f64 {
    tree.nearest(query.map(|c| c as f32)).map_or(f64::INFINITY, |i| norm(sub(cloud[i], query)))
}

fn tree_of(cloud: &[V]) -> KdTree {
    KdTree::build(&cloud.iter().map(|p| p.map(|c| c as f32)).collect::<Vec<_>>())
}

fn split(shapes: &[Shape], mode: &str, most: usize) -> Vec<Rows> {
    let everything: Rows = shapes.iter().enumerate().flat_map(|(k, s)| (0..s.tris.len()).map(move |t| (k, t))).collect();
    let solid: Vec<usize> = (0..shapes.len()).filter(|&k| !shapes[k].blended()).collect();
    if mode == "whole" || most <= 1 || solid.is_empty() {
        return vec![everything];
    }
    let mut parts: Vec<Rows> = components(&solid.iter().map(|&k| &shapes[k]).collect::<Vec<_>>())
        .into_iter()
        .map(|p| p.into_iter().map(|(k, t)| (solid[k], t)).collect())
        .collect();
    let mut clouds: Vec<Vec<V>> = parts.iter().map(|p| surface(&geometry(shapes, p))).collect();
    // By their own box, so a long thin plank counts for what it is however it leans.
    let mut sizes: Vec<f64> = clouds.iter().map(|c| norm(ptp(c))).collect();
    if mode == "bags" {
        // The earth a wall is dug into is no bag, and nothing to throw: it goes when the wall does.
        let mut sorted = sizes.clone();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let median = if n % 2 == 1 { sorted[n / 2] } else { (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0 };
        let keep: Vec<usize> = (0..n).filter(|&i| sizes[i] < 2.5 * median).collect();
        parts = keep.iter().map(|&i| parts[i].clone()).collect();
        clouds = keep.iter().map(|&i| clouds[i].clone()).collect();
        sizes = keep.iter().map(|&i| sizes[i]).collect();
    }
    let count = parts.len();
    let trees: Vec<KdTree> = clouds.iter().map(|c| tree_of(c)).collect();
    let boxes: Vec<(V, V)> = clouds.iter().map(|c| bounds(c)).collect();
    let mut near = vec![vec![f64::INFINITY; count]; count];
    for i in 0..count {
        for j in i + 1..count {
            let gap: V = std::array::from_fn(|k| 0f64.max((boxes[i].0[k] - boxes[j].1[k]).max(boxes[j].0[k] - boxes[i].1[k])));
            let mut d = norm(gap) + 1e3;
            if norm(gap) < 20.0 {
                let (from, to) = if clouds[j].len() < clouds[i].len() { (j, i) } else { (i, j) };
                d = clouds[from].iter().map(|&p| nearest(&trees[to], &clouds[to], p)).fold(f64::INFINITY, f64::min);
            }
            near[i][j] = d;
            near[j][i] = d;
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = (0..count).map(|i| (i, vec![i])).collect();
    let mut size: HashMap<usize, f64> = sizes.iter().copied().enumerate().collect();
    while groups.len() > 1 {
        let mut small = *groups.keys().next().unwrap();
        for &g in groups.keys() {
            if size[&g] < size[&small] {
                small = g;
            }
        }
        if groups.len() <= most && size[&small] > TINY {
            break;
        }
        let gaps: Vec<(usize, f64)> = groups
            .iter()
            .filter(|&(&other, _)| other != small)
            .map(|(&other, members)| (other, groups[&small].iter().flat_map(|&i| members.iter().map(move |&j| (i, j))).map(|(i, j)| near[i][j]).fold(f64::INFINITY, f64::min)))
            .collect();
        let closest = gaps.iter().map(|g| g.1).fold(f64::INFINITY, f64::min);
        // Of those it touches about equally, the smallest: merged bags and planks stay even.
        let key = |o: usize| if size[&small] > TINY { size[&o] } else { -size[&o] };
        let mut into = None;
        for &(o, g) in &gaps {
            if g <= closest + 2.0 && into.is_none_or(|i| key(o) < key(i)) {
                into = Some(o);
            }
        }
        let into = into.unwrap();
        let moved = groups.remove(&small).unwrap();
        groups.get_mut(&into).unwrap().extend(moved);
        let cloud: Vec<V> = groups[&into].iter().flat_map(|&i| clouds[i].iter().copied()).collect();
        size.insert(into, norm(ptp(&cloud)));
    }
    let mut pieces: Vec<Rows> = groups.values().map(|group| group.iter().flat_map(|&i| parts[i].iter().copied()).collect()).collect();
    // What is drawn over the solid parts goes with whichever piece each triangle lies on.
    let over: Rows = everything.iter().copied().filter(|r| !solid.contains(&r.0)).collect();
    if !over.is_empty() {
        let joined: Vec<Vec<V>> = groups.values().map(|group| group.iter().flat_map(|&i| clouds[i].iter().copied()).collect()).collect();
        let trees: Vec<KdTree> = joined.iter().map(|c| tree_of(c)).collect();
        for &(k, t) in &over {
            let centre = mean(&shapes[k].tris[t].map(|v| shapes[k].points[v]));
            let mut best = (0, f64::INFINITY);
            for (i, tree) in trees.iter().enumerate() {
                let d = nearest(tree, &joined[i], centre);
                if d < best.1 {
                    best = (i, d);
                }
            }
            pieces[best.0].push((k, t));
        }
    }
    pieces
}

fn hulls_of(cells: Vec<Vec<Tri>>) -> Vec<Vec<V>> {
    cells.iter().map(|cell| hull(&points_of(cell)).0).collect()
}

fn bodies_of(shapes: &[Shape], pieces: &[Rows], hulls_each: usize) -> Vec<Body> {
    pieces
        .iter()
        .map(|piece| {
            let solid: Rows = piece.iter().copied().filter(|r| !shapes[r.0].blended()).collect();
            let tris = geometry(shapes, if solid.is_empty() { piece } else { &solid });
            weigh(hulls_of(decompose(tris, hull_volume, hulls_each, 0.15)))
        })
        .collect()
}

/// A tree's body: the trunk and limbs the game gives it, as a hull round its leaves would roll like a ball.
fn trunk_of(collision: &[(bool, Vec<Tri>)]) -> Vec<Body> {
    let whole: Vec<Tri> = collision.iter().flat_map(|(_, t)| t.iter().copied()).collect();
    let mut trunk = clip(&whole, 2, ROOTS).1;
    if trunk.is_empty() {
        trunk = whole;
    }
    vec![weigh(hulls_of(decompose(trunk, hull_volume, 8, 0.1)))]
}

/// Each piece's kilograms: the class's range holds for a piece at most and for the object at least.
fn share_mass(bodies: &[Body], class: &Class, given: Option<f64>) -> Vec<f64> {
    let masses: Vec<f64> = bodies.iter().map(|b| (b.volume * UNIT.powi(3) * class.density).min(class.mass[1])).collect();
    let sum: f64 = masses.iter().sum();
    let total = given.filter(|&m| m != 0.0).unwrap_or_else(|| sum.max(class.mass[0]));
    // No piece under a twentieth of an even share: a feather beside a plank only jitters.
    let shares: Vec<f64> = masses.iter().map(|m| (m / sum).max(0.05 / bodies.len() as f64)).collect();
    let all: f64 = shares.iter().sum();
    shares.iter().map(|s| total * s / all).collect()
}

fn physics(bodies: &[Body], filter: u32) -> Result<Vec<u8>, String> {
    let f32s = |p: V| p.map(|c| c as f32);
    let shapes: Vec<MultiBodyShape> = bodies
        .iter()
        .map(|body| {
            let hulls: Vec<Vec<[f32; 3]>> = body.hulls.iter().map(|h| h.iter().map(|&p| f32s(sub(p, body.centre).map(|c| c * UNIT))).collect()).collect();
            match hulls.as_slice() {
                [hull] => MultiBodyShape::Polytope { vertices: hull.clone() },
                hulls => MultiBodyShape::Compound {
                    children: hulls
                        .iter()
                        .map(|hull| CompoundChild { transform: CompoundChild::identity_transform(), kind: CompoundChildKind::Polytope { vertices: hull.clone() } })
                        .collect(),
                },
            }
        })
        .collect();
    let metas: Vec<BodyMeta> = bodies
        .iter()
        .map(|body| {
            let position = f32s(body.centre.map(|c| c * UNIT));
            BodyMeta {
                layer: CLUTTER,
                collision_filter_info: Some(filter),
                filter_verbatim: true,
                body_flags: Some(LOOSE_BODY_FLAGS),
                body_flags_verbatim: true,
                contact_material: Some(ContactMaterial {
                    dynamic_friction: FRICTION,
                    static_friction: FRICTION,
                    restitution: RESTITUTION,
                    friction_combine_policy: 1,
                    restitution_combine_policy: 2,
                }),
                position: [position[0], position[1], position[2], 0.0],
                body_mass: Some(body.mass as f32),
                mass_distribution: Some(SourceMassDistribution {
                    center_of_mass: [0.0; 3],
                    volume: (body.volume * UNIT.powi(3)) as f32,
                    unit_inertia: f32s(body.moments.map(|m| m * UNIT * UNIT)),
                    major_axis_space: body.axes.map(|c| c as f32),
                }),
                ..BodyMeta::default()
            }
        })
        .collect();
    let options = BuildOptions { layer: CLUTTER, convex_radius: CONVEX_RADIUS, ..BuildOptions::default() };
    let materials: Vec<Option<u32>> = bodies.iter().map(|body| Some(body.material)).collect();
    let built = build_fo4_multi_body_collision(&shapes, &options, Some(&materials), Some(&metas)).map_err(|e| e.to_string())?;
    let mut file = HkxFile::read(&built).map_err(|e| e.to_string())?;
    let system = file.objects_mut().first_mut().ok_or("no physics system")?;
    for member in &mut system.members {
        let HkxValue::Array(rows) = &mut member.value else { continue };
        if member.name != "motionProperties" {
            continue;
        }
        for field in rows.iter_mut().filter_map(HkxValue::as_object_members_mut).flatten() {
            match field.name.as_str() {
                "linearDamping" => field.value = HkxValue::F32(DAMPING[0]),
                "angularDamping" => field.value = HkxValue::F32(DAMPING[1]),
                _ => {}
            }
        }
    }
    Ok(file.save())
}

#[allow(clippy::too_many_arguments)]
fn write_model(nif: &Nif, name: &[u8], shapes: &[Shape], pieces: &[Rows], bodies: &[Body], filter: u32, solid: bool) -> Result<Vec<u8>, String> {
    let blob = if solid { physics(bodies, filter)? } else { Vec::new() };
    let mut out = Writer::default();
    let root = out.add("NiNode", Vec::new());
    let bsx_name = out.string(b"BSX");
    let flags = if !solid {
        0
    } else if pieces.len() == 1 {
        BSX_ONE
    } else {
        BSX_MANY
    };
    let bsx = out.add("BSXFlags", [bsx_name.to_le_bytes(), flags.to_le_bytes()].concat()) as i32;
    let (mut system, mut children) = (None, Vec::new());
    for (i, (piece, body)) in pieces.iter().zip(bodies).enumerate() {
        let node = out.add("NiNode", Vec::new());
        let collision = if solid { out.add("bhkNPCollisionObject", Vec::new()) as i32 } else { -1 };
        if solid && system.is_none() {
            system = Some(out.add("bhkPhysicsSystem", [&(blob.len() as u32).to_le_bytes()[..], &blob].concat()) as i32);
        }
        if let (true, Some(system)) = (solid, system) {
            let mut data = (node as i32).to_le_bytes().to_vec();
            data.extend_from_slice(&0x80u16.to_le_bytes());
            data.extend_from_slice(&system.to_le_bytes());
            data.extend_from_slice(&(i as u32).to_le_bytes());
            out.blocks[collision as usize] = data;
        }
        // The node stands at the piece's centre of mass; the shapes step back by as much, their vertices untouched.
        let mut place = eye();
        for k in 0..3 {
            place[3][k] = f64::from(body.centre[k] as f32);
        }
        let mut drawn = Vec::new();
        let kinds: BTreeSet<usize> = piece.iter().map(|r| r.0).collect();
        for k in kinds {
            let mut local = shapes[k].world;
            for c in 0..3 {
                local[3][c] -= place[3][c];
            }
            let mut tris: Vec<usize> = piece.iter().filter(|r| r.0 == k).map(|r| r.1).collect();
            tris.sort_unstable();
            let tris: Vec<[usize; 3]> = tris.iter().map(|&t| shapes[k].tris[t]).collect();
            drawn.push(out.shape(nif, &shapes[k].name, &shapes[k], &tris, &local)?);
        }
        let mut data = out.av(format!("Piece{i:02}").as_bytes(), &place, &[], collision);
        data.extend_from_slice(&(drawn.len() as u32).to_le_bytes());
        drawn.iter().for_each(|d| data.extend_from_slice(&d.to_le_bytes()));
        out.blocks[node] = data;
        children.push(node as i32);
    }
    let mut data = out.av(name, &eye(), &[bsx], -1);
    data.extend_from_slice(&(children.len() as u32).to_le_bytes());
    children.iter().for_each(|c| data.extend_from_slice(&c.to_le_bytes()));
    out.blocks[root] = data;
    Ok(out.save())
}

/// What the plugin finds a baked copy of each drawn shape by.
fn signature(shapes: &[Shape]) -> Value {
    let rounded = |v: V, digits: i32| v.map(|c| round(c, digits)).to_vec();
    let entries: Vec<Value> = shapes
        .iter()
        .filter(|s| s.lit())
        .map(|s| {
            let mut end = 0;
            let across: Vec<Value> = s
                .lods
                .iter()
                .map(|&count| {
                    end += count;
                    let level: Vec<V> = s.tris.get(end.saturating_sub(count)..end.min(s.tris.len())).unwrap_or_default().iter().flat_map(|t| t.map(|v| s.points[v])).collect();
                    if level.is_empty() { json!(0) } else { json!(round(norm(ptp(&level)), 1)) }
                })
                .collect();
            let w = s.world;
            let mut at = rounded([w[3][0], w[3][1], w[3][2]], 3);
            at.push(round(norm([w[0][0], w[0][1], w[0][2]]), 4));
            let (lo, hi) = bounds(&s.points);
            json!({"tris": s.lods, "across": across, "at": at, "min": rounded(lo, 3), "max": rounded(hi, 3)})
        })
        .collect();
    Value::Array(entries)
}

fn solids(tris: Vec<Tri>) -> Vec<[f64; 6]> {
    decompose(tris, box_volume, 8, 0.1)
        .iter()
        .map(|cell| {
            let (lo, hi) = bounds(&points_of(cell));
            [lo[0], lo[1], lo[2], hi[0], hi[1], hi[2]].map(|v| round(v, 1))
        })
        .collect()
}

pub fn cut(source: &[u8], row: &Row, class: &Class) -> Result<Cut, String> {
    let nif = Nif::read(source)?;
    let places = node_places(&nif)?;
    let (shapes, mut notes) = drawn_shapes(&nif, &places)?;
    if !shapes.iter().any(Shape::lit) {
        return Err("it draws nothing".into());
    }
    let mode = row.pieces.as_deref().unwrap_or(&class.pieces);
    let pieces = split(&shapes, mode, row.max_pieces.unwrap_or(class.max_pieces).min(99));
    let (materials, layers, collision) = source_collision(&nif, &places)?;
    let mut bodies = if class.topples && !collision.is_empty() {
        trunk_of(&collision)
    } else {
        bodies_of(&shapes, &pieces, if pieces.len() == 1 { 8 } else { 4 })
    };
    let material = materials.first().copied().unwrap_or_else(|| material_crc(material_name(&class.material)));
    let masses = share_mass(&bodies, class, row.mass);
    for (body, mass) in bodies.iter_mut().zip(masses) {
        body.mass = mass;
        body.material = material;
    }
    let (root, _) = nif.object(nif.roots[0])?;
    let identity = eye();
    if (0..4).any(|i| (0..4).any(|j| (root.local[i][j] - identity[i][j]).abs() > 1e-4)) {
        notes.push("root node is not at the origin".into());
    }
    let filter = if class.pieces == "bags" { LOOSE } else { LINKED };
    let bytes = write_model(&nif, &root.name, &shapes, &pieces, &bodies, filter, !class.flattens)?;
    let points: Vec<V> = pieces.iter().flat_map(|p| points_of(&geometry(&shapes, p))).collect();
    let left = shapes.iter().map(|s| s.tris.len()).sum::<usize>() - pieces.iter().map(Vec::len).sum::<usize>();
    if left > 0 {
        notes.push(format!("{left} triangles of earth left out"));
    }
    let solid: Vec<&Shape> = shapes.iter().filter(|s| !s.blended()).collect();
    let solid = if solid.is_empty() { shapes.iter().collect() } else { solid };
    let mut felt: Vec<Tri> = collision.iter().flat_map(|(_, t)| t.iter().copied()).collect();
    if !(class.topples && !felt.is_empty()) {
        felt.extend(solid.iter().flat_map(|s| s.tris.iter().map(|t| t.map(|v| s.points[v]))));
    }
    let (lo, hi) = bounds(&points);
    let layers: BTreeSet<u32> = layers.into_iter().collect();
    let merged = layers.len() == 1 && layers.contains(&STATIC_LAYER);
    let mut runtime = json!({
        "class": row.class,
        "mass": round(bodies.iter().map(|b| b.mass).sum(), 2),
        "collides": collision.iter().any(|(fixed, _)| *fixed),
        "merged": merged,
        "solids": solids(felt),
        "shapes": signature(&shapes),
    });
    if merged {
        // Which triangles of a cell's merged collision are this model's.
        runtime["corners"] = json!(unique_rows(collision.iter().flat_map(|(_, t)| t.iter().flatten().copied()), 1).concat());
    }
    let pieces = pieces
        .iter()
        .zip(&bodies)
        .map(|(p, b)| Piece { triangles: p.len(), mass: round(b.mass, 3), hulls: b.hulls.len(), material: b.material, size: ptp(&b.hulls.concat()).map(|v| round(v, 1)) })
        .collect();
    notes.sort();
    notes.dedup();
    Ok(Cut {
        bytes,
        name: String::from_utf8_lossy(&root.name).into_owned(),
        bounds: [lo[0].floor(), lo[1].floor(), lo[2].floor(), hi[0].ceil(), hi[1].ceil(), hi[2].ceil()].map(|v| v as i64),
        runtime,
        pieces,
        notes,
    })
}

#[cfg(test)]
mod tests;
