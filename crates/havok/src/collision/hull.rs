// 3D Quickhull producing Havok polytope topology:
//   hull_verts   deduplicated vertices used by the hull (subset of input)
//   planes       [nx, ny, nz, d] per face (outward normals, d = -dot(n, point))
//   faces        (firstIndex u16, numIndices u8, minHalfAngle u8) per face
//   indices      flat index buffer consumed by faces
//   edges        (faceIdx u16, edgeIdx u8, padding u8) per edge
//   vertex_edges per-vertex first-edge: face_idx | (edge_idx << 16)
// Quickhull emits triangles; coplanar neighbors are then merged into polygonal faces (see `compute_hull_topology`).

use crate::math::cross;
use crate::error::{HavokError, HavokResult};

const EPS: f32 = 1e-7;
/// Used for squared lengths and cross-product magnitudes: comparing them to `EPS` rejected valid tiny hulls
/// (half-extent 7e-5 Havok units) as coincident.
const EPS_SQ: f32 = EPS * EPS;

/// Returns the deduplicated vertices and a remap table: `remap[old_idx] = new_idx`.
pub fn weld_vertices(input: &[[f32; 3]], epsilon: f32) -> (Vec<[f32; 3]>, Vec<usize>) {
    let mut welded: Vec<[f32; 3]> = Vec::with_capacity(input.len());
    let mut remap: Vec<usize> = vec![0; input.len()];
    for (i, &v) in input.iter().enumerate() {
        let found = welded
            .iter()
            .enumerate()
            .find(|(_, w)| dist_sq3(v, **w).sqrt() < epsilon);
        match found {
            Some((j, _)) => remap[i] = j,
            None => {
                remap[i] = welded.len();
                welded.push(v);
            }
        }
    }
    (welded, remap)
}

pub fn max_extent(verts: &[[f32; 3]]) -> f32 {
    if verts.is_empty() {
        return 0.0;
    }
    let (mut mn, mut mx) = (verts[0], verts[0]);
    for &v in verts.iter().skip(1) {
        for k in 0..3 {
            if v[k] < mn[k] {
                mn[k] = v[k];
            }
            if v[k] > mx[k] {
                mx[k] = v[k];
            }
        }
    }
    let dx = mx[0] - mn[0];
    let dy = mx[1] - mn[1];
    let dz = mx[2] - mn[2];
    dx.max(dy).max(dz)
}

#[inline]
fn dist_sq3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub(a, b);
    dot(d, d)
}

#[derive(Debug, Clone)]
pub struct HullTopology {
    pub vertices: Vec<[f32; 3]>,
    pub planes: Vec<[f32; 4]>,
    pub faces: Vec<(u16, u8, u8)>,
    /// Flat index buffer; faces[i] consumes faces[i].1 entries starting at faces[i].0.
    pub indices: Vec<u8>,
    pub edges: Vec<(u16, u8, u8)>,
    pub vertex_edges: Vec<u32>,
}

#[derive(Debug, Clone)]
struct Facet {
    verts: [usize; 3],
    plane: [f32; 4],
}

impl Facet {
    fn new(a: usize, b: usize, c: usize, verts: &[[f32; 3]], interior: [f32; 3]) -> Self {
        let pa = verts[a];
        let pb = verts[b];
        let pc = verts[c];
        let n = cross(sub(pb, pa), sub(pc, pa));
        let mag = length(n);
        let n = if mag < EPS_SQ {
            [0.0, 0.0, 1.0]
        } else {
            scale(n, 1.0 / mag)
        };
        let d = -(dot(n, pa));
        // If the right-hand-rule normal points inward, flip both the plane and the vertex order. Without the winding
        // flip, adjacent triangles can share a directed half-edge and face merging drops a polygon corner.
        let flipped = dot(n, interior) + d > 0.0;
        let plane = if flipped {
            let nf = scale(n, -1.0);
            [nf[0], nf[1], nf[2], -d]
        } else {
            [n[0], n[1], n[2], d]
        };
        let verts_out = if flipped { [a, c, b] } else { [a, b, c] };
        Facet {
            verts: verts_out,
            plane,
        }
    }

    fn signed_dist(&self, p: [f32; 3]) -> f32 {
        dot([self.plane[0], self.plane[1], self.plane[2]], p) + self.plane[3]
    }
}

/// `compute_hull_topology` with vertex welding: vertices closer than `max_extent * 1e-5` are welded first. Degenerate
/// inputs (collinear or near-coplanar) are inflated with synthetic off-axis vertices so a hull can always be formed.
pub fn compute_hull_topology_robust(input: &[[f32; 3]]) -> HavokResult<HullTopology> {
    if input.is_empty() {
        return Err(HavokError::InvalidInput("empty vertex set".to_string()));
    }
    let ext = max_extent(input);
    let eps = (ext * 1e-5_f32).max(1e-5);
    let (welded, _) = weld_vertices(input, eps);
    if welded.len() < 4 {
        return compute_hull_topology(&inflate_degenerate(&welded));
    }
    compute_hull_topology(&welded)
}

fn inflate_degenerate(input: &[[f32; 3]]) -> Vec<[f32; 3]> {
    let mut pts = input.to_vec();
    let ext = max_extent(input).max(1.0);
    let c = if !pts.is_empty() {
        let s: [f32; 3] = pts
            .iter()
            .fold([0.0; 3], |a, v| [a[0] + v[0], a[1] + v[1], a[2] + v[2]]);
        let n = pts.len() as f32;
        [s[0] / n, s[1] / n, s[2] / n]
    } else {
        [0.0; 3]
    };
    let r = ext * 0.5;
    for &off in &[
        [r, 0.0, 0.0_f32],
        [-r, 0.0, 0.0],
        [0.0, r, 0.0],
        [0.0, 0.0, r],
    ] {
        pts.push([c[0] + off[0], c[1] + off[1], c[2] + off[2]]);
    }
    pts
}

pub fn compute_hull_topology(input: &[[f32; 3]]) -> HavokResult<HullTopology> {
    if input.len() < 4 {
        return Err(HavokError::InvalidInput(
            "at least 4 non-coplanar vertices required".to_string(),
        ));
    }

    let mut min_x = 0usize;
    let mut max_x = 0usize;
    let mut min_y = 0usize;
    let mut max_y = 0usize;
    let mut min_z = 0usize;
    let mut max_z = 0usize;
    for (i, &v) in input.iter().enumerate() {
        if v[0] < input[min_x][0] {
            min_x = i;
        }
        if v[0] > input[max_x][0] {
            max_x = i;
        }
        if v[1] < input[min_y][1] {
            min_y = i;
        }
        if v[1] > input[max_y][1] {
            max_y = i;
        }
        if v[2] < input[min_z][2] {
            min_z = i;
        }
        if v[2] > input[max_z][2] {
            max_z = i;
        }
    }
    let extremes = [min_x, max_x, min_y, max_y, min_z, max_z];

    let (mut a, mut b) = (extremes[0], extremes[1]);
    let mut best_dist = dist_sq(input[a], input[b]);
    for &ei in &extremes {
        for &ej in &extremes {
            let d = dist_sq(input[ei], input[ej]);
            if d > best_dist {
                best_dist = d;
                a = ei;
                b = ej;
            }
        }
    }
    if best_dist < EPS_SQ {
        return Err(HavokError::InvalidInput(
            "all vertices are coincident".to_string(),
        ));
    }

    let mut c = usize::MAX;
    let mut best_line_dist = 0.0f32;
    let ab = sub(input[b], input[a]);
    for (i, &v) in input.iter().enumerate() {
        if i == a || i == b {
            continue;
        }
        let av = sub(v, input[a]);
        let d = length(cross(ab, av));
        if d > best_line_dist {
            best_line_dist = d;
            c = i;
        }
    }
    if c == usize::MAX || best_line_dist < EPS_SQ {
        return Err(HavokError::InvalidInput(
            "vertices are collinear".to_string(),
        ));
    }

    // Unit normal: an unnormalized one scales the distance by |AB x AC|, so small hulls (~0.005 Havok units) read as
    // coplanar.
    let n_abc = cross(sub(input[b], input[a]), sub(input[c], input[a]));
    let n_abc = scale(n_abc, 1.0 / length(n_abc));
    let mut d = usize::MAX;
    let mut best_plane_dist = 0.0f32;
    for (i, &v) in input.iter().enumerate() {
        if i == a || i == b || i == c {
            continue;
        }
        let dist = dot(n_abc, sub(v, input[a])).abs();
        if dist > best_plane_dist {
            best_plane_dist = dist;
            d = i;
        }
    }
    if d == usize::MAX || best_plane_dist < EPS {
        return Err(HavokError::InvalidInput(
            "vertices are coplanar — cannot form convex hull".to_string(),
        ));
    }

    let interior = scale(add(add(input[a], input[b]), add(input[c], input[d])), 0.25);

    let mut facets: Vec<Facet> = vec![
        Facet::new(a, b, c, input, interior),
        Facet::new(a, b, d, input, interior),
        Facet::new(a, c, d, input, interior),
        Facet::new(b, c, d, input, interior),
    ];

    let n_input = input.len();
    let mut assigned: Vec<Option<usize>> = vec![None; n_input]; // which facet each point is visible from
    let mut horizon_limit = 0usize;
    loop {
        let mut hull_vertices: std::collections::HashSet<usize> = Default::default();
        for facet in &facets {
            hull_vertices.extend(facet.verts.iter().copied());
        }
        let mut any_visible = false;
        for i in 0..n_input {
            if assigned[i].is_some() || hull_vertices.contains(&i) {
                continue;
            }
            for (fi, facet) in facets.iter().enumerate() {
                if facet.signed_dist(input[i]) > EPS {
                    assigned[i] = Some(fi);
                    any_visible = true;
                    break;
                }
            }
        }
        if !any_visible {
            break;
        }

        let mut best_pt = usize::MAX;
        let mut best_d = 0.0f32;
        for (i, &asgn) in assigned.iter().enumerate() {
            if let Some(fi) = asgn {
                let d = facets[fi].signed_dist(input[i]);
                if d > best_d {
                    best_d = d;
                    best_pt = i;
                }
            }
        }
        if best_pt == usize::MAX {
            break;
        }

        let p = input[best_pt];
        let visible: Vec<usize> = facets
            .iter()
            .enumerate()
            .filter(|(_, f)| f.signed_dist(p) > EPS)
            .map(|(fi, _)| fi)
            .collect();

        let mut edge_count: std::collections::HashMap<(usize, usize), usize> = Default::default();
        for &fi in &visible {
            let f = &facets[fi];
            for k in 0..3 {
                let e0 = f.verts[k];
                let e1 = f.verts[(k + 1) % 3];
                let key = (e0.min(e1), e0.max(e1));
                *edge_count.entry(key).or_insert(0) += 1;
            }
        }
        let mut horizon: Vec<(usize, usize)> = edge_count
            .into_iter()
            .filter(|(_, count)| *count == 1)
            .map(|(e, _)| e)
            .collect();
        // Canonical horizon order: `edge_count` is a HashMap, so facet push order would be random per build. Sorting
        // makes the merged-face output bytes reproducible.
        horizon.sort_unstable();

        if horizon.is_empty() {
            break;
        }

        // After swap_remove the index map changes, so every assignment is cleared and re-derived next iteration.
        let mut to_remove = visible.clone();
        to_remove.sort_unstable_by(|a, b| b.cmp(a)); // descending so indices stay valid
        for fi in &to_remove {
            facets.swap_remove(*fi);
        }

        for asgn in assigned.iter_mut() {
            *asgn = None;
        }

        for (e0, e1) in &horizon {
            facets.push(Facet::new(*e0, *e1, best_pt, input, interior));
        }

        // Safety valve
        horizon_limit += 1;
        if horizon_limit > 10_000 {
            break;
        }
    }

    let mut used: std::collections::HashSet<usize> = Default::default();
    for f in &facets {
        used.extend(f.verts.iter().copied());
    }
    let mut used_sorted: Vec<usize> = used.into_iter().collect();
    used_sorted.sort_unstable();
    let hull_verts: Vec<[f32; 3]> = used_sorted.iter().map(|&i| input[i]).collect();
    let old_to_new: std::collections::HashMap<usize, usize> = used_sorted
        .iter()
        .enumerate()
        .map(|(new, &old)| (old, new))
        .collect();

    // Merge coplanar adjacent facets into polygonal faces: two coplanar triangles give a 0/180 degree dihedral in
    // hknpConvexPolytopeShape's edge table, an engine lookup derefs null and workshop sphere casts crash. Vanilla emits
    // one polygon per plane, so facets are grouped by plane and each group's boundary loop becomes one face.
    let merged = merge_coplanar_facets(&facets, &old_to_new, &hull_verts);
    if let Some(reduced) = without_excess_face_vertices(&hull_verts, &merged) {
        return compute_hull_topology(&reduced);
    }

    let mut out_planes: Vec<[f32; 4]> = Vec::with_capacity(merged.len());
    let mut out_faces: Vec<(u16, u8, u8)> = Vec::with_capacity(merged.len());
    let mut out_indices: Vec<u8> = Vec::new();
    let mut out_edges: Vec<(u16, u8, u8)> = Vec::new();

    for (fi, merged_face) in merged.iter().enumerate() {
        out_planes.push(merged_face.plane);
        let first_idx = checked_len::<u16>("hull face index offset", out_indices.len())?;
        let n = checked_len::<u8>("hull face vertex count", merged_face.indices.len())?;
        for &vi in &merged_face.indices {
            out_indices.push(checked_len::<u8>("hull vertex index", vi)?);
        }
        out_faces.push((first_idx, n, 0u8));
        for k in 0..(n as usize) {
            out_edges.push((fi as u16, k as u8, 0u8));
        }
    }

    let n_hull = hull_verts.len();
    let mut vertex_edges: Vec<u32> = vec![0u32; n_hull];
    for &(fi, k, _) in out_edges.iter() {
        let base = (fi as usize) * 3;
        let vi = out_indices[base + k as usize] as usize;
        let encoded = (fi as u32) | ((k as u32) << 16);
        if vertex_edges[vi] == 0 {
            vertex_edges[vi] = encoded;
        }
    }

    Ok(HullTopology {
        vertices: hull_verts,
        planes: out_planes,
        faces: out_faces,
        indices: out_indices,
        edges: out_edges,
        vertex_edges,
    })
}

struct MergedFace {
    /// Hull-remapped vertex indices of the boundary polygon, CCW seen from the outward normal.
    indices: Vec<usize>,
    plane: [f32; 4],
}

/// Tolerance for treating two planes as coplanar: a cosine threshold of ~1e-4 is ~0.8 degrees of divergence, and `d` is
/// in havok-scaled units (~1.0 across a set-dressing object), so the same tolerance matches the angle bound.
const PLANE_EPS: f32 = 1e-4;

/// FO4's hull contact code copies a touching face into a fixed stack buffer, and a 36-vertex face overruns it. FO4's
/// own hulls stop at 16.
const MAX_FACE_VERTICES: usize = 16;

fn planes_equal(a: &[f32; 4], b: &[f32; 4]) -> bool {
    (a[0] - b[0]).abs() < PLANE_EPS
        && (a[1] - b[1]).abs() < PLANE_EPS
        && (a[2] - b[2]).abs() < PLANE_EPS
        && (a[3] - b[3]).abs() < PLANE_EPS
}

fn merge_coplanar_facets(
    facets: &[Facet],
    old_to_new: &std::collections::HashMap<usize, usize>,
    hull_verts: &[[f32; 3]],
) -> Vec<MergedFace> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_planes: Vec<[f32; 4]> = Vec::new();
    for (fi, facet) in facets.iter().enumerate() {
        let mut found = None;
        for (gi, gp) in group_planes.iter().enumerate() {
            if planes_equal(gp, &facet.plane) {
                found = Some(gi);
                break;
            }
        }
        match found {
            Some(gi) => groups[gi].push(fi),
            None => {
                groups.push(vec![fi]);
                group_planes.push(facet.plane);
            }
        }
    }

    let mut out = Vec::with_capacity(groups.len());
    for (group, plane) in groups.iter().zip(group_planes.iter()) {
        let indices = if group.len() == 1 {
            facets[group[0]]
                .verts
                .iter()
                .map(|v| *old_to_new.get(v).unwrap())
                .collect()
        } else {
            extract_boundary_loop(facets, group, old_to_new)
                .unwrap_or_else(|| flat_outline(hull_verts, facets, group, old_to_new, plane))
        };
        out.push(MergedFace {
            indices,
            plane: *plane,
        });
    }
    out
}

/// The hull's vertices less those that put a face over [`MAX_FACE_VERTICES`], or `None` when every face fits. A face
/// keeps its farthest vertex in each of 16 directions; opposite faces share the directions, so a cylinder keeps the
/// same corners at both ends.
fn without_excess_face_vertices(vertices: &[[f32; 3]], faces: &[MergedFace]) -> Option<Vec<[f32; 3]>> {
    let mut dropped = vec![false; vertices.len()];
    for face in faces.iter().filter(|face| face.indices.len() > MAX_FACE_VERTICES) {
        let (u, v) = face_axes(&face.plane);
        let kept: Vec<usize> = (0..MAX_FACE_VERTICES)
            .map(|step| {
                let (sin, cos) = (step as f32 * std::f32::consts::TAU / MAX_FACE_VERTICES as f32).sin_cos();
                let direction = add(scale(u, cos), scale(v, sin));
                let reach = |index: usize| dot(vertices[index], direction);
                face.indices.iter().copied().max_by(|&a, &b| reach(a).total_cmp(&reach(b))).unwrap()
            })
            .collect();
        for &index in face.indices.iter().filter(|index| !kept.contains(index)) {
            dropped[index] = true;
        }
    }
    dropped
        .contains(&true)
        .then(|| vertices.iter().zip(&dropped).filter(|(_, dropped)| !**dropped).map(|(vertex, _)| *vertex).collect())
}

/// Boundary polygon of a coplanar facet group as an ordered loop of hull-remapped vertex indices: edges with no reverse
/// twin in the group are chained tip-to-tail. `None` when the chain never returns to its start (a pinched boundary).
fn extract_boundary_loop(
    facets: &[Facet],
    group: &[usize],
    old_to_new: &std::collections::HashMap<usize, usize>,
) -> Option<Vec<usize>> {
    use std::collections::HashMap;

    let remap = |v: usize| -> usize { *old_to_new.get(&v).unwrap() };

    let mut edges: HashMap<(usize, usize), i32> = HashMap::new();
    for &fi in group {
        let f = &facets[fi];
        let a = remap(f.verts[0]);
        let b = remap(f.verts[1]);
        let c = remap(f.verts[2]);
        *edges.entry((a, b)).or_insert(0) += 1;
        *edges.entry((b, c)).or_insert(0) += 1;
        *edges.entry((c, a)).or_insert(0) += 1;
    }

    // Boundary edges: (a->b) with no (b->a) in the group. A pinched boundary can give one source vertex several
    // boundary edges; sorting makes the kept edge independent of HashMap order.
    let mut boundary_edges: Vec<(usize, usize)> = edges
        .iter()
        .filter_map(|(&(a, b), &count)| {
            let reverse = edges.get(&(b, a)).copied().unwrap_or(0);
            if count > 0 && reverse == 0 {
                Some((a, b))
            } else {
                None
            }
        })
        .collect();
    boundary_edges.sort_unstable();
    let boundary: HashMap<usize, usize> = boundary_edges.into_iter().collect();

    if boundary.is_empty() {
        // Degenerate group (single edge or all internal): emit the first triangle so the polytope still has a valid
        // face.
        let f = &facets[group[0]];
        return Some(vec![remap(f.verts[0]), remap(f.verts[1]), remap(f.verts[2])]);
    }

    // Chain boundary edges tip-to-tail. Start at the minimum vertex index for a canonical rotation: HashMap key order
    // is random per build, so an arbitrary start would emit byte-different faces.
    let &start = boundary.keys().min().unwrap();
    let mut loop_verts = vec![start];
    let mut current = start;
    loop {
        let next = *boundary.get(&current)?;
        if next == start {
            return Some(loop_verts);
        }
        if loop_verts.len() == boundary.len() {
            return None;
        }
        loop_verts.push(next);
        current = next;
    }
}

/// The convex outline of a coplanar group's vertices, CCW about the plane normal.
fn flat_outline(
    vertices: &[[f32; 3]],
    facets: &[Facet],
    group: &[usize],
    old_to_new: &std::collections::HashMap<usize, usize>,
    plane: &[f32; 4],
) -> Vec<usize> {
    let (u, v) = face_axes(plane);
    let mut points: Vec<(f32, f32, usize)> = group
        .iter()
        .flat_map(|&facet| facets[facet].verts)
        .map(|vertex| old_to_new[&vertex])
        .map(|index| (dot(vertices[index], u), dot(vertices[index], v), index))
        .collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
    points.dedup();
    let chain = |points: &mut dyn Iterator<Item = (f32, f32, usize)>| {
        let mut side: Vec<(f32, f32, usize)> = Vec::new();
        for p in points {
            while let [.., a, b] = side[..] {
                if (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) > 0.0 {
                    break;
                }
                side.pop();
            }
            side.push(p);
        }
        side.pop();
        side
    };
    let mut outline = chain(&mut points.iter().copied());
    outline.extend(chain(&mut points.iter().rev().copied()));
    if outline.len() < 3 {
        return facets[group[0]].verts.iter().map(|vertex| old_to_new[vertex]).collect();
    }
    outline.into_iter().map(|point| point.2).collect()
}

/// Two unit axes spanning a face, `u × v` along its normal.
fn face_axes(plane: &[f32; 4]) -> ([f32; 3], [f32; 3]) {
    let normal = [plane[0], plane[1], plane[2]];
    let flattest = (0..3).min_by(|&a, &b| normal[a].abs().total_cmp(&normal[b].abs())).unwrap();
    let mut axis = [0.0; 3];
    axis[flattest] = 1.0;
    let u = cross(normal, axis);
    let u = scale(u, 1.0 / length(u));
    (u, cross(normal, u))
}

#[inline]
fn checked_len<T: TryFrom<usize>>(field: &str, value: usize) -> HavokResult<T> {
    T::try_from(value).map_err(|_| {
        HavokError::InvalidInput(format!("{field} {value} does not fit {}", std::any::type_name::<T>()))
    })
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
#[inline]
fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}
#[inline]
fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub(a, b);
    dot(d, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A box with two coplanar triangles per face must merge into exactly 6 unique planes; duplicate planes trigger the
    /// workshop-sweep crash.
    #[test]
    fn hull_with_more_than_255_vertices_is_an_error_not_truncated() {
        let count = 400;
        let verts: Vec<[f32; 3]> = (0..count)
            .map(|i| {
                let y = 1.0 - 2.0 * (i as f32 + 0.5) / count as f32;
                let r = (1.0 - y * y).sqrt();
                let theta = i as f32 * 2.399_963;
                [r * theta.cos(), y, r * theta.sin()]
            })
            .collect();
        let err = compute_hull_topology_robust(&verts).unwrap_err().to_string();
        assert!(err.contains("hull vertex index") && err.contains("does not fit u8"), "{err}");
    }

    /// A 36-sided disc whose flat faces would overrun FO4's stack buffer.
    #[test]
    fn round_faces_stay_within_the_engine_limit() {
        let radius = 0.743f32;
        let verts: Vec<[f32; 3]> = (0..72)
            .map(|i| {
                let angle = (i / 2) as f32 * std::f32::consts::TAU / 36.0;
                let x = if i % 2 == 0 { -0.0992 } else { 0.0992 };
                [x, radius * angle.cos(), radius * angle.sin()]
            })
            .collect();
        let hull = compute_hull_topology_robust(&verts).expect("wheel hull");
        let largest = hull.faces.iter().map(|face| face.1).max().unwrap();
        assert_eq!(usize::from(largest), MAX_FACE_VERTICES);
        for vertex in &hull.vertices {
            assert!(verts.contains(vertex), "{vertex:?} is not a source vertex");
        }
        for axis in 1..3 {
            let reach = hull.vertices.iter().map(|v| v[axis].abs()).fold(0.0, f32::max);
            assert!(reach > radius * 0.98, "axis {axis} reaches only {reach}");
        }
    }

    /// Two triangles of a pentagon that touch in one corner: the boundary walk must not circle the second one.
    #[test]
    fn pinched_face_takes_each_corner_once() {
        let vertices: Vec<[f32; 3]> = (0..5)
            .map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / 5.0;
                [angle.cos(), angle.sin(), 0.0]
            })
            .collect();
        let plane = [0.0, 0.0, 1.0, 0.0];
        let facets = [Facet { verts: [0, 1, 2], plane }, Facet { verts: [2, 3, 4], plane }];
        let same = (0..5).map(|i| (i, i)).collect();
        let merged = merge_coplanar_facets(&facets, &same, &vertices);
        assert_eq!(merged.len(), 1);
        let mut corners = merged[0].indices.clone();
        let first = corners.iter().position(|&corner| corner == 0).unwrap();
        corners.rotate_left(first);
        assert_eq!(corners, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn coplanar_facets_merge_to_unique_planes() {
        let verts: Vec<[f32; 3]> = vec![
            [-1.0, -1.0, -1.0],
            [1.0, -1.0, -1.0],
            [1.0, 1.0, -1.0],
            [-1.0, 1.0, -1.0],
            [-1.0, -1.0, 1.0],
            [1.0, -1.0, 1.0],
            [1.0, 1.0, 1.0],
            [-1.0, 1.0, 1.0],
        ];
        let hull = compute_hull_topology_robust(&verts).expect("hull built");

        assert_eq!(
            hull.faces.len(),
            6,
            "cube must collapse to 6 polygonal faces (got {})",
            hull.faces.len()
        );
        assert_eq!(
            hull.planes.len(),
            6,
            "cube must have 6 unique planes (got {})",
            hull.planes.len()
        );
        for (fi, &(_, num_indices, _)) in hull.faces.iter().enumerate() {
            assert_eq!(
                num_indices, 4,
                "cube face {fi} must be a quad (numIndices=4, got {num_indices})"
            );
        }

        for i in 0..hull.planes.len() {
            for j in (i + 1)..hull.planes.len() {
                assert!(
                    !planes_equal(&hull.planes[i], &hull.planes[j]),
                    "plane[{i}]={:?} and plane[{j}]={:?} are duplicates",
                    hull.planes[i],
                    hull.planes[j],
                );
            }
        }
        // The merged plane count (8) must match the unique-plane count vanilla emits for this geometry.
        let verts: Vec<[f32; 3]> = vec![
            [-0.734537, -0.444401, 0.000000],
            [-0.734537, 0.553338, 0.000000],
            [0.732185, 0.553338, 0.000000],
            [0.732185, -0.444401, 0.000000],
            [-0.734537, -0.444401, 1.535690],
            [0.732185, -0.444401, 1.535690],
            [0.732185, 0.553338, 1.535690],
            [-0.734537, 0.553338, 1.535690],
            [-0.648573, -0.549418, 0.000000],
            [0.646221, -0.549418, 0.000000],
            [0.646221, -0.549418, 1.535690],
            [-0.648573, -0.549418, 1.535690],
        ];
        let hull = compute_hull_topology_robust(&verts).expect("hull built");
        assert_eq!(
            hull.planes.len(),
            8,
            "bank-base hull must have 8 unique planes (got {}); pre-fix it \
             emitted 20 (triangulated facets each with their own plane), which \
             crashed the FO4 broadphase on workshop sphere casts.",
            hull.planes.len()
        );
        assert_eq!(hull.faces.len(), 8);
    }
}
