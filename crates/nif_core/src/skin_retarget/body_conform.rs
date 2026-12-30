//! Conform a translated outfit to the FO4 body's surface.
//! The limb retarget leaves girth and the torso as authored, so an FNV/FO3 outfit keeps its source body inside and looks
//! shrunk (FO4 hides the naked body under the BODY slot). Every outfit vertex near the body that lies inside it, or closer
//! than `CLEARANCE`, is pushed out along the body's normal, and the push is spread over the outfit's surface so seams and
//! pockets move with the cloth. Cloth already clear of the body is left as authored.

use std::collections::{HashMap, HashSet};

use super::body_morph::barycentric;
use super::{BindMatrix, SkinnedShape, add, cross, dot, length, posed_vertices, scale, set_point, skinned_shapes, sub, triangles, vertex_views};
use crate::model::{NifFile, NifValue};

/// Vanilla FO4 clothing sits on the body surface (Vault 111 suit: p10 -0.2, median ~0.2).
pub(super) const CLEARANCE: f64 = 0.25;
/// How far behind the cloth a tucked bare-body vertex sits, and how far in front it still belongs under that cloth (a hand past a cuff does not).
const TUCK_GAP: f64 = 0.1;
const TUCK_REACH: f64 = 1.5;
/// A collar keeps a little more off the face and head rear: the neck skin moves under it.
pub(super) const HEAD_CLEARANCE: f64 = 0.35;
/// Body surface farther than this does not pull a vertex (hands, hats, loose coat tails).
const REACH: f64 = 6.0;
/// A body point on an open edge (neck, wrists, ankles) only counts for vertices this close to the
/// edge's plane, so the collar just over the neck seam is fitted but a glove past the wrist is not.
const EDGE_REACH: f64 = 1.5;
/// A fan hub at least `depth` inside plugs a collar, bandana or waistband from inside it, hidden, unless
/// it faces the way it is pushed by more than `facing` (cosine), as sunk cloth does.
struct PlugRule {
    depth: f64,
    facing: f64,
}
/// Real collar cloth sinks up to 2.9 into the torso's neck.
const BODY_PLUG: PlugRule = PlugRule { depth: 3.0, facing: 0.5 };
/// A plug in the neck can be a steep cone facing any way.
const HEAD_PLUG: PlugRule = PlugRule { depth: 2.0, facing: 1.0 };
const SMOOTHING_PASSES: usize = 12;
/// A part of its own no farther than this off larger cloth lies on it (a chest radio's front is 2.4 off its suit).
const CARRIED_REACH: f64 = 3.0;
/// How far the body normals under a part must agree (length of their mean): 0.7 and up for radios and shoulder straps, near 0
/// for belts and sleeves, which go around the body and fit it themselves.
const ONE_SIDED: f64 = 0.5;
const CARRIED_SMOOTHING_PASSES: usize = 4;

#[derive(Default)]
struct BodySurface {
    triangles: Vec<[[f64; 3]; 3]>,
    normals: Vec<[f64; 3]>,
    open: Vec<[bool; 3]>,
    corners: Vec<[usize; 3]>,
}

pub(super) struct ReferenceSurface {
    surface: BodySurface,
    grid: TriangleGrid,
}

impl ReferenceSurface {
    pub(super) fn new(meshes: &[&NifFile], worlds: &HashMap<String, BindMatrix>) -> Self {
        let mut surface = BodySurface::default();
        for mesh in meshes {
            for shape in skinned_shapes(mesh) {
                append_shape(&mut surface, &posed_vertices(mesh, &shape, worlds), &triangles(&mesh.blocks[shape.shape]));
            }
        }
        let grid = TriangleGrid::new(&surface.triangles, REACH);
        Self { surface, grid }
    }

    /// How far `p` lies out from the nearest triangle within `REACH` along its normal (negative: inside), and that
    /// normal; `None` with no triangle near, or past an open edge.
    pub(super) fn offset(&self, p: [f64; 3]) -> Option<(f64, [f64; 3])> {
        let mut scratch = Vec::new();
        let (i, q, edge) = match self.grid.candidates(p, &mut scratch) {
            Some(candidates) => nearest_among(p, &self.surface, candidates.iter().map(|&i| i as usize)),
            None => nearest_among(p, &self.surface, 0..self.surface.triangles.len()),
        }?;
        let n = self.surface.normals[i];
        let offset = sub(p, q);
        let along = dot(offset, n);
        (!edge.is_some_and(|e| self.surface.open[i][e]) || length(sub(offset, scale(n, along))) <= EDGE_REACH).then_some((along, n))
    }

    #[cfg(test)]
    pub(super) fn from_triangles(points: &[[f64; 3]], tris: &[[usize; 3]]) -> Self {
        let mut surface = BodySurface::default();
        append_shape(&mut surface, &points.iter().copied().map(Some).collect::<Vec<_>>(), tris);
        let grid = TriangleGrid::new(&surface.triangles, REACH);
        Self { surface, grid }
    }

    pub(super) fn centre(&self) -> [f64; 3] {
        let corners = self.surface.triangles.iter().flatten();
        let (lo, hi) = corners.fold(([f64::MAX; 3], [f64::MIN; 3]), |(lo, hi), p| (std::array::from_fn(|k| lo[k].min(p[k])), std::array::from_fn(|k| hi[k].max(p[k]))));
        scale(add(lo, hi), 0.5)
    }
}

fn append_shape(surface: &mut BodySurface, posed: &[Option<[f64; 3]>], tris: &[[usize; 3]]) {
    let mut edge_use: HashMap<(usize, usize), usize> = HashMap::new();
    for t in tris {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            *edge_use.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    let points: Vec<[f64; 3]> = posed.iter().flatten().copied().collect();
    if points.is_empty() {
        return;
    }
    let centroid = scale(points.iter().fold([0.0; 3], |acc, p| add(acc, *p)), 1.0 / points.len() as f64);
    let first = surface.triangles.len();
    let mut signed_volume = 0.0;
    for t in tris {
        let (Some(Some(a)), Some(Some(b)), Some(Some(c))) = (posed.get(t[0]), posed.get(t[1]), posed.get(t[2])) else { continue };
        let n = cross(sub(*b, *a), sub(*c, *a));
        let len = length(n);
        if len < 1e-9 {
            continue;
        }
        signed_volume += dot(sub(*a, centroid), n);
        surface.triangles.push([*a, *b, *c]);
        surface.normals.push(scale(n, 1.0 / len));
        surface.open.push([(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].map(|(x, y)| edge_use[&(x.min(y), x.max(y))] == 1));
        surface.corners.push(*t);
    }
    // Normals point away from each shape's centre whichever way it winds; about the centroid
    // this also holds for open shells such as the face and the head rear.
    if signed_volume < 0.0 {
        surface.normals[first..].iter_mut().for_each(|n| *n = scale(*n, -1.0));
    }
}

/// Shape by shape: fur over a vest over a skin strip is three layers. An `under_skin` (shape, triangle) is no layer over it.
pub(super) fn tuck_skin_behind_cloth(nif: &mut NifFile, skin: &[SkinnedShape], cloth: &[SkinnedShape], under_skin: &HashSet<(usize, [usize; 3])>) -> usize {
    let mut moved = 0;
    for layer in cloth {
        let mut surface = BodySurface::default();
        let positions: Vec<Option<[f64; 3]>> = vertex_views(nif, layer.shape).iter().map(|v| Some(v.position)).collect();
        let over: Vec<_> = triangles(&nif.blocks[layer.shape]).into_iter().filter(|&t| !under_skin.contains(&(layer.shape, t))).collect();
        append_shape(&mut surface, &positions, &over);
        if surface.triangles.is_empty() {
            continue;
        }
        let grid = TriangleGrid::new(&surface.triangles, REACH);
        let mut scratch = Vec::new();
        for shape in skin {
            let facing = vertex_normals(&vertex_views(nif, shape.shape).iter().map(|v| v.position).collect::<Vec<_>>(), &triangles(&nif.blocks[shape.shape]));
            let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
            for (vertex, facing) in vertices.iter_mut().zip(facing) {
                let NifValue::Struct(fields) = vertex else { continue };
                let Some(value) = fields.get_mut("Vertex") else { continue };
                let Some(p) = super::point(value) else { continue };
                let Some(candidates) = grid.candidates(p, &mut scratch) else { continue };
                let mut best: Option<(f64, usize, [f64; 3], Option<usize>)> = None;
                for &i in candidates {
                    // The inside and the edges of a thick strap: behind those is no place under it.
                    if dot(surface.normals[i as usize], facing) < 0.0 {
                        continue;
                    }
                    let (q, edge) = closest_on_triangle(p, &surface.triangles[i as usize]);
                    let d = length(sub(p, q));
                    if d < REACH && best.is_none_or(|(bd, ..)| d < bd) {
                        best = Some((d, i as usize, q, edge));
                    }
                }
                let Some((_, i, q, edge)) = best else { continue };
                let n = surface.normals[i];
                let offset = sub(p, q);
                let along = dot(offset, n);
                if edge.is_some() && length(sub(offset, scale(n, along))) > EDGE_REACH {
                    continue;
                }
                if along > -TUCK_GAP && along < TUCK_REACH {
                    set_point(value, add(p, scale(n, -TUCK_GAP - along)));
                    moved += 1;
                }
            }
        }
    }
    moved
}

fn vertex_normals(points: &[[f64; 3]], tris: &[[usize; 3]]) -> Vec<[f64; 3]> {
    let mut normals = vec![[0.0; 3]; points.len()];
    for t in tris {
        let n = cross(sub(points[t[1]], points[t[0]]), sub(points[t[2]], points[t[0]]));
        for &v in t {
            normals[v] = add(normals[v], n);
        }
    }
    normals
}

/// Closest point on triangle `t` to `p` and the open edge it lies on, if any (Ericson, RTCD 5.1.5).
pub(crate) fn closest_on_triangle(p: [f64; 3], t: &[[f64; 3]; 3]) -> ([f64; 3], Option<usize>) {
    let [a, b, c] = *t;
    let (ab, ac, ap) = (sub(b, a), sub(c, a), sub(p, a));
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, Some(0));
    }
    let bp = sub(p, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return (b, Some(1));
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return (add(a, scale(ab, d1 / (d1 - d3))), Some(0));
    }
    let cp = sub(p, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return (c, Some(2));
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return (add(a, scale(ac, d2 / (d2 - d6))), Some(2));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        return (add(b, scale(sub(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6)))), Some(1));
    }
    let denom = 1.0 / (va + vb + vc);
    (add(a, add(scale(ab, vb * denom), scale(ac, vc * denom))), None)
}

/// Uniform grid over triangles with cell size `reach`: every triangle closer than `reach` to a point is in the 3x3x3 cells
/// around it. Candidates come back in ascending triangle order, so a scan over them picks the same triangle (and tie) as a scan over all.
pub(super) struct TriangleGrid {
    reach: f64,
    cells: rustc_hash::FxHashMap<[i64; 3], Vec<u32>>,
    /// Triangles with a non-finite corner: no cell holds them, so every query sees them.
    unplaced: Vec<u32>,
}

impl TriangleGrid {
    pub(super) fn new<'t>(triangles: impl IntoIterator<Item = &'t [[f64; 3]; 3]>, reach: f64) -> Self {
        let mut grid = Self { reach, cells: Default::default(), unplaced: Vec::new() };
        for (i, t) in triangles.into_iter().enumerate() {
            if !t.iter().flatten().all(|c| c.is_finite()) {
                grid.unplaced.push(i as u32);
                continue;
            }
            // The margin keeps a triangle in the neighbour cell when rounding puts a point almost exactly `reach` over a cell boundary.
            const MARGIN: f64 = 1e-6;
            let lo = grid.cell(std::array::from_fn(|k| t[0][k].min(t[1][k]).min(t[2][k]) - MARGIN));
            let hi = grid.cell(std::array::from_fn(|k| t[0][k].max(t[1][k]).max(t[2][k]) + MARGIN));
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        grid.cells.entry([x, y, z]).or_default().push(i as u32);
                    }
                }
            }
        }
        grid
    }

    fn cell(&self, p: [f64; 3]) -> [i64; 3] {
        p.map(|c| (c / self.reach).floor() as i64)
    }

    /// The triangles that can lie within `reach` of `p`, ascending; `None` for a non-finite `p` (the caller scans
    /// everything).
    pub(super) fn candidates<'b>(&self, p: [f64; 3], out: &'b mut Vec<u32>) -> Option<&'b [u32]> {
        if !p.iter().all(|c| c.is_finite()) {
            return None;
        }
        out.clear();
        out.extend_from_slice(&self.unplaced);
        let [x, y, z] = self.cell(p);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    if let Some(cell) = self.cells.get(&[x + dx, y + dy, z + dz]) {
                        out.extend_from_slice(cell);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
}

fn required_push(p: [f64; 3], body: &BodySurface, clearance: f64) -> Option<(f64, [f64; 3])> {
    required_push_among(p, body, 0..body.triangles.len(), clearance)
}

fn nearest_among(p: [f64; 3], body: &BodySurface, candidates: impl Iterator<Item = usize>) -> Option<(usize, [f64; 3], Option<usize>)> {
    let mut best: Option<(f64, usize, [f64; 3], Option<usize>)> = None;
    for i in candidates {
        let (q, edge) = closest_on_triangle(p, &body.triangles[i]);
        let d = length(sub(p, q));
        if d < REACH && best.is_none_or(|(bd, ..)| d < bd) {
            best = Some((d, i, q, edge));
        }
    }
    best.map(|(_, i, q, edge)| (i, q, edge))
}

/// [`required_push`] over `candidates` (ascending), which must hold every triangle within `REACH`.
fn required_push_among(p: [f64; 3], body: &BodySurface, candidates: impl Iterator<Item = usize>, clearance: f64) -> Option<(f64, [f64; 3])> {
    let (i, q, edge) = nearest_among(p, body, candidates)?;
    let n = body.normals[i];
    let offset = sub(p, q);
    let along = dot(offset, n);
    if edge.is_some_and(|e| body.open[i][e]) && length(sub(offset, scale(n, along))) > EDGE_REACH {
        return None;
    }
    (along < clearance).then_some((clearance - along, n))
}

/// Pushes the retargeted shapes off the body and head meshes: the head and head rear carry the neck above the body seam,
/// which a collar must not cut into.
pub(super) fn conform_to_body(nif: &mut NifFile, shapes: &[SkinnedShape], reference: &ReferenceSurface, clearance: f64) -> usize {
    push_off(nif, shapes, reference, clearance, &BODY_PLUG, true)
}

pub(super) fn conform_to_head(nif: &mut NifFile, shapes: &[SkinnedShape], head: &ReferenceSurface) -> usize {
    push_off(nif, shapes, head, HEAD_CLEARANCE, &HEAD_PLUG, false)
}

/// Pushes each `(position, distance, direction)` of `pushes` out, spread over the surface as [`conform_to_body`] spreads its push.
pub(super) fn spread_pushes(nif: &mut NifFile, shapes: &[SkinnedShape], pushes: &[([f64; 3], f64, [f64; 3])]) -> usize {
    let graph = cloth_graph(nif, shapes);
    let mut required = vec![None; graph.positions.len()];
    for &(p, distance, direction) in pushes {
        if let Some(&node) = graph.node_of.get(&node_key(p)) {
            required[node] = Some((distance, direction));
        }
    }
    apply(nif, shapes, &graph, &spread(&graph, &required))
}

/// Whether `hub`'s neighbours lie all around it, seen from above, as those of a fan across the neck
/// or waist do; a collar's lie along its wall or to one side of it.
fn is_plug(hub: [f64; 3], neighbours: impl Iterator<Item = [f64; 3]>) -> bool {
    let mut angles: Vec<f64> = neighbours.map(|p| (p[1] - hub[1]).atan2(p[0] - hub[0])).collect();
    angles.sort_by(f64::total_cmp);
    let (Some(first), Some(last)) = (angles.first(), angles.last()) else { return false };
    let widest = angles.windows(2).map(|w| w[1] - w[0]).fold(first + std::f64::consts::TAU - last, f64::max);
    widest < std::f64::consts::FRAC_PI_2 * 1.5
}

/// Moves each part that lies on larger cloth (a radio, a strap, a zip) with that cloth: pushed off the body vertex by vertex, its
/// sunk back comes out through its front.
fn carry_parts(graph: &ClothGraph, push: &mut [[f64; 3]], body: &ReferenceSurface) {
    let parts = connected_parts(&graph.members);
    let mut part_of = vec![0; graph.positions.len()];
    for (part, nodes) in parts.iter().enumerate() {
        nodes.iter().for_each(|&node| part_of[node] = part);
    }
    // Largest first, so a strap on the radio follows a radio that has already moved.
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|&part| std::cmp::Reverse(parts[part].len()));
    let mut rank = vec![0; parts.len()];
    order.iter().enumerate().for_each(|(at, &part)| rank[part] = at);

    let tris: Vec<[usize; 3]> = graph.shape_triangles.iter().flatten().copied().collect();
    let corners: Vec<[[f64; 3]; 3]> = tris.iter().map(|t| t.map(|node| graph.positions[node])).collect();
    let grid = TriangleGrid::new(&corners, CARRIED_REACH);
    let mut scratch = Vec::new();
    for part in order {
        let under: Option<Vec<(usize, [f64; 3])>> = parts[part]
            .iter()
            .map(|&node| {
                let p = graph.positions[node];
                let larger = grid.candidates(p, &mut scratch)?.iter().map(|&i| i as usize).filter(|&i| rank[part_of[tris[i][0]]] < rank[part]);
                let nearest = larger.map(|i| (i, closest_on_triangle(p, &corners[i]).0)).min_by(|a, b| length(sub(p, a.1)).total_cmp(&length(sub(p, b.1))));
                nearest.filter(|&(_, q)| length(sub(p, q)) < CARRIED_REACH)
            })
            .collect();
        let Some(under) = under else { continue };
        let (mut facing, mut above, mut near) = ([0.0; 3], 0.0, 0.0);
        for (&node, &(_, q)) in parts[part].iter().zip(&under) {
            let p = graph.positions[node];
            let Some(candidates) = body.grid.candidates(p, &mut scratch) else { continue };
            let Some((i, ..)) = nearest_among(p, &body.surface, candidates.iter().map(|&i| i as usize)) else { continue };
            let normal = body.surface.normals[i];
            facing = add(facing, normal);
            above += dot(sub(p, q), normal);
            near += 1.0;
        }
        // A shirt front under a jacket's collar is no part on it.
        if above <= 0.0 || length(facing) < ONE_SIDED * near {
            continue;
        }
        let mut carried: HashMap<usize, [f64; 3]> = parts[part]
            .iter()
            .zip(&under)
            .map(|(&node, &(i, q))| {
                let weights = barycentric(q, &corners[i]);
                (node, (0..3).fold([0.0; 3], |acc, k| add(acc, scale(push[tris[i][k]], weights[k]))))
            })
            .collect();
        // The part's front and back lie over different triangles, whose own pushes would bend it.
        for _ in 0..CARRIED_SMOOTHING_PASSES {
            carried = carried
                .iter()
                .map(|(&node, &own)| {
                    let near = &graph.members[node];
                    let mean = scale(near.iter().fold([0.0; 3], |acc, n| add(acc, carried[n])), 1.0 / near.len().max(1) as f64);
                    (node, if near.is_empty() { own } else { scale(add(own, mean), 0.5) })
                })
                .collect();
        }
        let bend = |of: &dyn Fn(usize) -> [f64; 3]| -> f64 { parts[part].iter().flat_map(|&a| graph.members[a].iter().map(move |&b| (a, b))).map(|(a, b)| length(sub(of(a), of(b)))).sum() };
        // Neckwear over the shoulders bends less on its own.
        if bend(&|node| carried[&node]) > bend(&|node| push[node]) {
            continue;
        }
        for (node, moved) in carried {
            push[node] = moved;
        }
    }
}

fn push_off(nif: &mut NifFile, shapes: &[SkinnedShape], reference: &ReferenceSurface, clearance: f64, plug: &PlugRule, carry: bool) -> usize {
    let ReferenceSurface { surface, grid } = reference;
    if surface.triangles.is_empty() {
        return 0;
    }
    let graph = cloth_graph(nif, shapes);
    let mut scratch = Vec::new();
    let mut required: Vec<Option<(f64, [f64; 3])>> = graph
        .positions
        .iter()
        .map(|&p| match grid.candidates(p, &mut scratch) {
            Some(candidates) => required_push_among(p, surface, candidates.iter().map(|&i| i as usize), clearance),
            None => required_push(p, surface, clearance),
        })
        .collect();
    // Plug hubs stay inside: pushed out to the throat, a bandana's fan hub spreads the fan over the whole neck, and a trouser
    // waist cap's hub drags the waistband out from the belly. Sunk cloth (a shoulder, a trouser seat) can have neighbours all around too.
    let mut facing = vec![[0.0; 3]; graph.positions.len()];
    for t in graph.shape_triangles.iter().flatten() {
        let [a, b, c] = t.map(|node| graph.positions[node]);
        let normal = cross(sub(b, a), sub(c, a));
        t.iter().for_each(|&node| facing[node] = add(facing[node], normal));
    }
    for (node, need) in required.iter_mut().enumerate() {
        if need.is_some_and(|(d, n)| d > plug.depth && dot(facing[node], n).abs() <= plug.facing * length(facing[node])) && is_plug(graph.positions[node], graph.members[node].iter().map(|&n| graph.positions[n])) {
            *need = None;
        }
    }
    let mut push = spread(&graph, &required);
    if carry {
        carry_parts(&graph, &mut push, reference);
    }
    apply(nif, shapes, &graph, &push)
}

/// Pushes `shapes` (power armor plates) out over `points` (the frame under them): a point outside its nearest plate, or
/// closer than `clearance` under it, moves that triangle's corners out along its normal to `clearance` over the point,
/// spread like the body conform. A point beside a plate's open edge (a gap) or more than `reach` out moves nothing.
pub(super) fn cover_points(nif: &mut NifFile, shapes: &[SkinnedShape], points: &[[f64; 3]], clearance: f64, reach: f64) -> usize {
    let graph = cloth_graph(nif, shapes);
    let nodes: Vec<Option<[f64; 3]>> = graph.positions.iter().copied().map(Some).collect();
    let mut plates = BodySurface::default();
    for tris in &graph.shape_triangles {
        append_shape(&mut plates, &nodes, tris);
    }
    let grid = TriangleGrid::new(&plates.triangles, REACH);
    let mut scratch = Vec::new();
    let mut required: Vec<Option<(f64, [f64; 3])>> = vec![None; graph.positions.len()];
    for &p in points {
        let Some(candidates) = grid.candidates(p, &mut scratch) else { continue };
        let Some((i, q, edge)) = nearest_among(p, &plates, candidates.iter().map(|&i| i as usize)) else { continue };
        let n = plates.normals[i];
        let offset = sub(p, q);
        let along = dot(offset, n);
        let beside_edge = edge.is_some_and(|e| plates.open[i][e]) && length(sub(offset, scale(n, along))) > EDGE_REACH;
        if along > reach || beside_edge || along + clearance <= 0.0 {
            continue;
        }
        for corner in plates.corners[i] {
            if required[corner].is_none_or(|(need, _)| along + clearance > need) {
                required[corner] = Some((along + clearance, n));
            }
        }
    }
    apply(nif, shapes, &graph, &spread(&graph, &required))
}

/// One node per position across `shapes`, so shapes sharing a seam (UpperBody / Arms) move together.
pub(super) struct ClothGraph {
    pub(super) node_of: HashMap<[i64; 3], usize>,
    positions: Vec<[f64; 3]>,
    pub(super) members: Vec<Vec<usize>>,
    shape_triangles: Vec<Vec<[usize; 3]>>,
}

pub(super) fn node_key(p: [f64; 3]) -> [i64; 3] {
    p.map(|c| (c * 1000.0).round() as i64)
}

/// The nodes of each piece `neighbours` connects.
pub(super) fn connected_parts(neighbours: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut seen = vec![false; neighbours.len()];
    let mut parts = Vec::new();
    for start in 0..neighbours.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut nodes = vec![start];
        let mut at = 0;
        while let Some(&node) = nodes.get(at) {
            at += 1;
            for &next in &neighbours[node] {
                if !std::mem::replace(&mut seen[next], true) {
                    nodes.push(next);
                }
            }
        }
        parts.push(nodes);
    }
    parts
}

pub(super) fn cloth_graph(nif: &NifFile, shapes: &[SkinnedShape]) -> ClothGraph {
    let mut graph = ClothGraph { node_of: HashMap::new(), positions: Vec::new(), members: Vec::new(), shape_triangles: Vec::new() };
    for shape in shapes {
        let views = vertex_views(nif, shape.shape);
        let ids: Vec<usize> = views
            .iter()
            .map(|v| {
                *graph.node_of.entry(node_key(v.position)).or_insert_with(|| {
                    graph.positions.push(v.position);
                    graph.positions.len() - 1
                })
            })
            .collect();
        graph.members.resize(graph.positions.len(), Vec::new());
        let mut tris = Vec::new();
        for t in triangles(&nif.blocks[shape.shape]) {
            let [a, b, c] = t.map(|v| ids.get(v).copied());
            if let (Some(a), Some(b), Some(c)) = (a, b, c) {
                for (x, y) in [(a, b), (b, c), (c, a)] {
                    graph.members[x].push(y);
                    graph.members[y].push(x);
                }
                tris.push([a, b, c]);
            }
        }
        graph.shape_triangles.push(tris);
    }
    graph
}

/// Spreads each node's `required` push (a distance along a normal) to the cloth around it, keeping every node at least its own.
fn spread(graph: &ClothGraph, required: &[Option<(f64, [f64; 3])>]) -> Vec<[f64; 3]> {
    let members = &graph.members;
    let mut push: Vec<[f64; 3]> = required.iter().map(|r| r.map_or([0.0; 3], |(d, n)| scale(n, d))).collect();
    if push.iter().all(|d| length(*d) == 0.0) {
        return push;
    }
    for _ in 0..SMOOTHING_PASSES {
        let spread: Vec<[f64; 3]> = (0..push.len())
            .map(|i| {
                if members[i].is_empty() {
                    return push[i];
                }
                let mean = scale(members[i].iter().fold([0.0; 3], |acc, &j| add(acc, push[j])), 1.0 / members[i].len() as f64);
                scale(add(push[i], mean), 0.5)
            })
            .collect();
        push = spread
            .into_iter()
            .zip(required)
            .map(|(d, r)| match r {
                Some((need, n)) if dot(d, *n) < *need => add(d, scale(*n, need - dot(d, *n))),
                _ => d,
            })
            .collect();
    }
    push
}

fn apply(nif: &mut NifFile, shapes: &[SkinnedShape], graph: &ClothGraph, push: &[[f64; 3]]) -> usize {
    let mut moved = 0;
    for shape in shapes {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices.iter_mut() {
            let NifValue::Struct(fields) = vertex else { continue };
            let Some(value) = fields.get_mut("Vertex") else { continue };
            let Some(p) = super::point(value) else { continue };
            let Some(&node) = graph.node_of.get(&node_key(p)) else { continue };
            if length(push[node]) > 1e-6 {
                set_point(value, add(p, push[node]));
                moved += 1;
            }
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fan_hub_inside_the_body_stays_there_and_its_sunk_rim_comes_out() {
        let ring = |radius: f64, z: f64| -> Vec<[f64; 3]> {
            (0..12).map(|k| (k as f64 * std::f64::consts::TAU / 12.0).sin_cos()).map(|(s, c)| [radius * c, radius * s, z]).collect()
        };
        let neck: Vec<_> = ring(4.0, -5.0).into_iter().chain(ring(4.0, 5.0)).map(Some).collect();
        let walls: Vec<[usize; 3]> = (0..12).flat_map(|k| { let n = (k + 1) % 12; [[k, n, 12 + n], [k, 12 + n, 12 + k]] }).collect();
        let mut surface = BodySurface::default();
        append_shape(&mut surface, &neck, &walls);
        let grid = TriangleGrid::new(&surface.triangles, REACH);
        let head = ReferenceSurface { surface, grid };

        for plug in [&HEAD_PLUG, &BODY_PLUG] {
            let mut nif = NifFile::new("fo4");
            let id = nif.add_block("BSTriShape", None);
            let points: Vec<[f64; 3]> = ring(3.6, 0.0).into_iter().chain([[0.0, 0.5, 0.0]]).collect();
            let vertices = points.iter().map(|p| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3(p.map(|c| c as f32)))].into_iter().collect())).collect();
            let fan = (0..12u64).map(|k| NifValue::Struct([("v1", k), ("v2", (k + 1) % 12), ("v3", 12)].into_iter().map(|(n, v)| (n.to_string(), NifValue::UInt(v))).collect())).collect();
            nif.blocks[id].set_field("Vertex Data", NifValue::Array(vertices));
            nif.blocks[id].set_field("Triangles", NifValue::Array(fan));
            push_off(&mut nif, &[SkinnedShape { shape: id, bones: Vec::new() }], &head, HEAD_CLEARANCE, plug, false);

            let moved: Vec<[f64; 3]> = vertex_views(&nif, id).iter().map(|v| v.position).collect();
            assert!(length(sub(moved[12], points[12])) < 0.5, "the hub stays inside: {:?}", moved[12]);
            assert!(moved[..12].iter().all(|p| p[0].hypot(p[1]) > 4.0), "the rim clears the neck: {moved:?}");
        }
    }

    /// A sheet sunk 0.5 into a flat body, a box on it and a patch under it.
    #[test]
    fn a_box_on_the_cloth_moves_with_it_whole_and_a_patch_under_it_does_not() {
        let square = |half: f64, z: f64| [[-half, -half, z], [half, -half, z], [half, half, z], [-half, half, z]];
        let mut body = square(40.0, -20.0).to_vec();
        body.extend(square(40.0, 0.0));
        let slab = [[0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4], [1, 2, 6], [1, 6, 5], [2, 3, 7], [2, 7, 6], [3, 0, 4], [3, 4, 7]];
        let body = ReferenceSurface::from_triangles(&body, &slab);

        let mut nif = NifFile::new("fo4");
        let mut shape_of = |points: Vec<[f64; 3]>, tris: &[[usize; 3]]| {
            let id = nif.add_block("BSTriShape", None);
            nif.blocks[id].set_field("Vertex Data", NifValue::Array(points.iter().map(|p| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3(p.map(|c| c as f32)))].into_iter().collect())).collect()));
            let tris = tris.iter().map(|t| NifValue::Struct([("v1", t[0]), ("v2", t[1]), ("v3", t[2])].into_iter().map(|(k, v)| (k.to_string(), NifValue::UInt(v as u64))).collect())).collect();
            nif.blocks[id].set_field("Triangles", NifValue::Array(tris));
            SkinnedShape { shape: id, bones: Vec::new() }
        };
        let grid = (0..5).flat_map(|x| (0..5).map(move |y| [x as f64 * 2.0 - 4.0, y as f64 * 2.0 - 4.0, -0.5])).collect();
        let cells: Vec<[usize; 3]> = (0..4).flat_map(|x| (0..4).flat_map(move |y| { let v = x * 5 + y; [[v, v + 5, v + 6], [v, v + 6, v + 1]] })).collect();
        let sheet = shape_of(grid, &cells);
        let radio = shape_of(square(1.0, -0.6).into_iter().chain(square(1.0, 1.5)).collect(), &slab);
        let patch = shape_of(square(1.0, -2.0).to_vec(), &[[0, 1, 2], [0, 2, 3]]);
        let rise = |nif: &NifFile, shape: &SkinnedShape, from: f64| vertex_views(nif, shape.shape).iter().map(|v| v.position[2] - from).collect::<Vec<_>>();

        conform_to_body(&mut nif, &[sheet.clone(), radio.clone(), patch.clone()], &body, CLEARANCE);
        assert!(rise(&nif, &sheet, -0.5).iter().all(|z| (z - 0.75).abs() < 1e-5));
        assert!(rise(&nif, &radio, -0.6)[..4].iter().chain(&rise(&nif, &radio, 1.5)[4..]).all(|z| (z - 0.75).abs() < 1e-5), "the box keeps its height");
        assert!(rise(&nif, &patch, -2.0).iter().all(|z| (z - 2.25).abs() < 1e-5), "the patch clears the body itself");
    }

    #[test]
    fn skin_in_front_of_cloth_is_tucked_behind_it_and_the_rest_is_left() {
        let mut nif = NifFile::new("fo4");
        let mut shape_of = |points: &[[f32; 3]], triangles: &[[u64; 3]]| {
            let id = nif.add_block("BSTriShape", None);
            let vertices = points.iter().map(|p| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3(*p))].into_iter().collect())).collect();
            let tris = triangles
                .iter()
                .map(|t| NifValue::Struct([("v1", t[0]), ("v2", t[1]), ("v3", t[2])].into_iter().map(|(k, v)| (k.to_string(), NifValue::UInt(v))).collect()))
                .collect();
            nif.blocks[id].set_field("Vertex Data", NifValue::Array(vertices));
            nif.blocks[id].set_field("Triangles", NifValue::Array(tris));
            SkinnedShape { shape: id, bones: Vec::new() }
        };
        let cloth = shape_of(&[[-5.0, -5.0, 0.0], [5.0, -5.0, 0.0], [5.0, 5.0, 0.0], [-5.0, 5.0, 0.0]], &[[0, 1, 2], [0, 2, 3]]);
        let skin = shape_of(&[[1.0, 1.0, 0.5], [-1.0, 1.0, -3.0], [1.0, -1.0, 4.0]], &[]);
        assert_eq!(tuck_skin_behind_cloth(&mut nif, std::slice::from_ref(&skin), std::slice::from_ref(&cloth), &HashSet::new()), 1);
        let Some(NifValue::Array(vertices)) = nif.blocks[skin.shape].get_field("Vertex Data") else { panic!() };
        let z = |i: usize| match &vertices[i] {
            NifValue::Struct(f) => match f.get("Vertex") {
                Some(NifValue::Vec3(v)) => v[2],
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert!((z(0) + TUCK_GAP as f32).abs() < 1e-5, "{}", z(0));
        assert_eq!((z(1), z(2)), (-3.0, 4.0));
    }

    /// A 10 x 10 plate (a closed box's lid) over a strut whose tip pokes 0.5 through the middle of its triangles.
    #[test]
    fn a_plate_moves_out_over_a_strut_poking_through_it() {
        let mut nif = NifFile::new("fo4");
        let id = nif.add_block("BSTriShape", None);
        let corners: [[f32; 3]; 8] = [[-5.0, -5.0, 0.0], [5.0, -5.0, 0.0], [5.0, 5.0, 0.0], [-5.0, 5.0, 0.0], [-5.0, -5.0, -10.0], [5.0, -5.0, -10.0], [5.0, 5.0, -10.0], [-5.0, 5.0, -10.0]];
        let faces: [[u64; 3]; 12] = [[0, 1, 2], [0, 2, 3], [4, 6, 5], [4, 7, 6], [0, 4, 5], [0, 5, 1], [1, 5, 6], [1, 6, 2], [2, 6, 7], [2, 7, 3], [3, 7, 4], [3, 4, 0]];
        nif.blocks[id].set_field("Vertex Data", NifValue::Array(corners.iter().map(|p| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3(*p))].into_iter().collect())).collect()));
        let tris = faces.iter().map(|t| NifValue::Struct([("v1", t[0]), ("v2", t[1]), ("v3", t[2])].into_iter().map(|(k, v)| (k.to_string(), NifValue::UInt(v))).collect())).collect();
        nif.blocks[id].set_field("Triangles", NifValue::Array(tris));
        let plate = SkinnedShape { shape: id, bones: Vec::new() };
        let lid = |nif: &NifFile| vertex_views(nif, id).iter().take(4).map(|v| v.position[2]).collect::<Vec<_>>();

        let deep_and_beside = [[0.0, 0.0, -5.0], [1.0, 1.0, 5.0]];
        assert_eq!(cover_points(&mut nif, std::slice::from_ref(&plate), &deep_and_beside, 1.0, 4.0), 0, "a point well inside, or 5 out, moves nothing");
        assert!(cover_points(&mut nif, std::slice::from_ref(&plate), &[[0.5, 0.5, 0.5]], 1.0, 4.0) > 0);
        let z = lid(&nif);
        assert!(z.iter().filter(|z| (**z - 1.5).abs() < 1e-5).count() >= 3 && z.iter().all(|z| *z > 0.0), "the poked triangle clears the tip by 1: {z:?}");
    }

    #[test]
    fn grid_candidates_give_the_brute_force_answer() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut body = BodySurface::default();
        for i in 0..400 {
            let base = [next() * 40.0 - 20.0, next() * 40.0 - 20.0, next() * 60.0];
            let t = [base, [base[0] + next() * 3.0, base[1], base[2] + next()], [base[0], base[1] + next() * 3.0, base[2]]];
            body.triangles.push(t);
            body.normals.push(cross(sub(t[1], t[0]), sub(t[2], t[0])));
            body.open.push([i % 3 == 0, i % 5 == 0, false]);
            if i % 50 == 0 {
                // Exact duplicates: the scan must keep picking the lower index on a tie.
                body.triangles.push(t);
                body.normals.push([0.0, 0.0, 1.0]);
                body.open.push([false; 3]);
            }
        }
        let mut points: Vec<[f64; 3]> = (0..3000).map(|_| [next() * 50.0 - 25.0, next() * 50.0 - 25.0, next() * 70.0 - 5.0]).collect();
        points.extend([[REACH, 0.0, 2.0 * REACH], [-REACH, REACH, 0.0], body.triangles[7][1], [f64::NAN, 0.0, 0.0]]);
        let grid = TriangleGrid::new(&body.triangles, REACH);
        let mut scratch = Vec::new();
        for p in points {
            let fast = match grid.candidates(p, &mut scratch) {
                Some(candidates) => required_push_among(p, &body, candidates.iter().map(|&i| i as usize), CLEARANCE),
                None => required_push(p, &body, CLEARANCE),
            };
            let slow = required_push(p, &body, CLEARANCE);
            assert_eq!(format!("{fast:?}"), format!("{slow:?}"), "{p:?}");
        }
    }
}
