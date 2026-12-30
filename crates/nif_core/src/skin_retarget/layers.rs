//! Keeps an outfit's cloth layers apart through the fit. The retarget, body conform and neck weld move each shape on its
//! own, so layers can land on one surface and z-fight.
//! A vertex just outside another shape is pinned to its closest point before the fit and pushed back out to its source
//! offset afterwards; one just under another shape before the head conform is pinned and moved back under it too, since a
//! conform can push it out through the layer over it.
//! A shape can be two layers (a coat's skirt over its own trousers): a vertex is a layer over its own shape where that part
//! is far along the mesh. Cloth folded flat onto itself is lifted where vertices of the coat's front come out through it.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use rustc_hash::FxHashMap;

use super::body_conform::{TriangleGrid, closest_on_triangle, node_key};
use super::body_morph::barycentric;
use super::{HEAD_BONES, SkinnedShape, VertexView, add, cross, dot, is_finger, length, scale, set_point, sub, triangles, vertex_views};
use crate::model::{NifFile, NifValue};

/// An outer layer farther than this off the shape under it is loose cloth, not a layer on it.
pub(super) const LAYER_REACH: f64 = 1.5;
/// Cloth hanging this far over another shape is still over it (a bandana hangs 2.6 off a shirt).
pub(super) const LOOSE_REACH: f64 = 3.0;
/// Closer than this is the same surface (a seam shared with the neighbouring shape), not a layer.
const LAYER_MIN: f64 = 0.02;
/// Own-shape triangles nearer than this along the mesh are the sheet a vertex lies in, not a layer under it.
const SHEET_REACH: f64 = 4.0;
const SKIRT_SHEET_REACH: f64 = 12.0;
/// Trousers lie up to 2.9 under the skirt of their own coat, deeper than a layer on another shape.
const SKIRT_REACH: f64 = 3.0;
/// How far under another shape a vertex goes back to, like tucked skin; its whole pinned depth would bare FO4's neck at a
/// collar's edge. Trousers under their own coat bare nothing and go back all the way.
const COVER_GAP: f64 = 0.1;
/// A fold lies on its own cloth where the way along the mesh is this many times the gap between them.
const FOLD_RATIO: f64 = 3.0;
/// Cloth folded flat lies within this of the cloth under it, and is lifted only where that came through it by no more:
/// lifting every thinned fold pushes as many layers through each other as it parts.
const FOLD_GAP: f64 = 0.3;

pub(super) struct LayerPin {
    shape: usize,
    vertex: usize,
    under: usize,
    corners: [usize; 3],
    weights: [f64; 3],
    outward: f64,
    offset: f64,
}

pub(super) struct FoldPin {
    shape: usize,
    vertex: usize,
    over: [usize; 3],
    outward: f64,
    depth: f64,
}

struct Shell {
    shape: usize,
    tris: Vec<[usize; 3]>,
    corners: Vec<[[f64; 3]; 3]>,
    /// +1 or -1: turns each triangle's winding normal away from the shape's centre.
    outward: f64,
    /// Each vertex's position node: UV seams split vertices the mesh does not split.
    node: Vec<usize>,
    links: Vec<Vec<(usize, f64)>>,
}

impl Shell {
    /// Nearest node first: in any other order a dense mesh (the Khajiit head) is walked hundreds of times over per vertex.
    fn sheet(&self, vertex: usize, reach: f64) -> FxHashMap<usize, f64> {
        let mut reached = FxHashMap::from_iter([(self.node[vertex], 0.0)]);
        // The bits of distances, which are never negative, sort as the distances do.
        let mut frontier = BinaryHeap::from([Reverse((0.0_f64.to_bits(), self.node[vertex]))]);
        while let Some(Reverse((at, node))) = frontier.pop() {
            let at = f64::from_bits(at);
            if at > reached[&node] {
                continue;
            }
            for &(next, step) in &self.links[node] {
                let to = at + step;
                if to < reach && reached.get(&next).is_none_or(|&d| to < d) {
                    reached.insert(next, to);
                    frontier.push(Reverse((to.to_bits(), next)));
                }
            }
        }
        reached
    }
}

fn shell(nif: &NifFile, shape: usize) -> Shell {
    let positions: Vec<[f64; 3]> = vertex_views(nif, shape).iter().map(|v| v.position).collect();
    let tris: Vec<[usize; 3]> = triangles(&nif.blocks[shape]).into_iter().filter(|t| t.iter().all(|&v| v < positions.len())).collect();
    let corners: Vec<[[f64; 3]; 3]> = tris.iter().map(|t| t.map(|v| positions[v])).collect();
    let centroid = scale(positions.iter().fold([0.0; 3], |acc, p| add(acc, *p)), 1.0 / positions.len().max(1) as f64);
    let signed_volume: f64 = corners.iter().map(|[a, b, c]| dot(sub(*a, centroid), cross(sub(*b, *a), sub(*c, *a)))).sum();
    let mut ids: HashMap<[i64; 3], usize> = HashMap::new();
    let node: Vec<usize> = positions.iter().map(|&p| { let next = ids.len(); *ids.entry(node_key(p)).or_insert(next) }).collect();
    let mut links = vec![Vec::new(); ids.len()];
    for t in &tris {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            let step = length(sub(positions[a], positions[b]));
            links[node[a]].push((node[b], step));
            links[node[b]].push((node[a], step));
        }
    }
    Shell { shape, tris, corners, outward: if signed_volume < 0.0 { -1.0 } else { 1.0 }, node, links }
}

fn unit_normal(t: &[[f64; 3]; 3], outward: f64) -> Option<[f64; 3]> {
    let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
    let len = length(n);
    (len > 1e-9).then(|| scale(n, outward / len))
}

fn weighted_to(views: &[VertexView], shape: &SkinnedShape, bone: impl Fn(&str) -> bool) -> Vec<bool> {
    views.iter().map(|v| v.bones.iter().any(|&(b, w)| w > 0.0 && shape.bones.get(b).is_some_and(|name| bone(name)))).collect()
}

/// A glove's fingers lie beside each other, not over each other: FO4's hand spreads them differently, and a fingertip pushed
/// back out to its source gap from the next finger spikes.
pub(super) fn pin_layers(nif: &NifFile, shapes: &[SkinnedShape]) -> Vec<LayerPin> {
    let shells: Vec<Shell> = shapes.iter().map(|s| shell(nif, s.shape)).filter(|s| !s.tris.is_empty()).collect();
    let grids: Vec<TriangleGrid> = shells.iter().map(|s| TriangleGrid::new(&s.corners, LAYER_REACH)).collect();
    let mut pins = Vec::new();
    let mut scratch = Vec::new();
    for shape in shapes {
        let views = vertex_views(nif, shape.shape);
        let on_finger = weighted_to(&views, shape, is_finger);
        for (vertex, view) in views.iter().enumerate() {
            let p = view.position;
            let mut best: Option<(f64, usize, usize, [f64; 3])> = None;
            for (s, under) in shells.iter().enumerate() {
                let own = under.shape == shape.shape;
                if own && on_finger[vertex] {
                    continue;
                }
                let Some(candidates) = grids[s].candidates(p, &mut scratch) else { continue };
                let sheet = (own && vertex < under.node.len()).then(|| under.sheet(vertex, SHEET_REACH));
                for &i in candidates {
                    if own && under.tris[i as usize].iter().any(|&v| on_finger[v]) {
                        continue;
                    }
                    if sheet.as_ref().is_some_and(|sheet| under.tris[i as usize].iter().any(|&v| sheet.contains_key(&under.node[v]))) {
                        continue;
                    }
                    let (q, _) = closest_on_triangle(p, &under.corners[i as usize]);
                    let d = length(sub(p, q));
                    if d < LAYER_REACH && best.is_none_or(|(bd, ..)| d < bd) {
                        best = Some((d, s, i as usize, q));
                    }
                }
            }
            let Some((d, s, i, q)) = best else { continue };
            let under = &shells[s];
            let Some(n) = unit_normal(&under.corners[i], under.outward) else { continue };
            let offset = dot(sub(p, q), n);
            // Off to the side of the shape (past its edge) is a neighbour, not a layer over it.
            if offset < LAYER_MIN || offset < 0.5 * d {
                continue;
            }
            pins.push(LayerPin {
                shape: shape.shape,
                vertex,
                under: under.shape,
                corners: under.tris[i],
                weights: barycentric(q, &under.corners[i]),
                outward: under.outward,
                offset,
            });
        }
    }
    pins
}

/// Pins every vertex lying under a fold of its own shape that faces the same way (the far face of thick cloth does not).
/// Cloth that follows the neck is left to the neck weld and the head conform: a lifted collar spikes out at the throat.
pub(super) fn pin_folds(nif: &NifFile, shapes: &[SkinnedShape]) -> Vec<FoldPin> {
    let mut pins = Vec::new();
    let mut scratch = Vec::new();
    for shape in shapes {
        let shell = shell(nif, shape.shape);
        if shell.tris.is_empty() {
            continue;
        }
        let grid = TriangleGrid::new(&shell.corners, LAYER_REACH);
        let views = vertex_views(nif, shape.shape);
        let on_neck = weighted_to(&views, shape, |name| HEAD_BONES.contains(&name));
        let mut facing = vec![[0.0; 3]; shell.node.len()];
        for (t, [a, b, c]) in shell.tris.iter().zip(&shell.corners) {
            let normal = scale(cross(sub(*b, *a), sub(*c, *a)), shell.outward);
            t.iter().for_each(|&v| facing[v] = add(facing[v], normal));
        }
        let mut over: Vec<Option<(f64, usize)>> = vec![None; views.len()];
        for (vertex, view) in views.iter().enumerate() {
            let p = view.position;
            let Some(candidates) = grid.candidates(p, &mut scratch) else { continue };
            let mut sheet = None;
            let mut best: Option<(f64, usize)> = None;
            for i in candidates.iter().map(|&i| i as usize) {
                let Some((offset, n)) = layer_offset(p, &shell, i) else { continue };
                let depth = -offset;
                if !(LAYER_MIN..LAYER_REACH).contains(&depth) || best.is_some_and(|(d, _)| d <= depth) || dot(facing[vertex], n) <= 0.0 {
                    continue;
                }
                let sheet = sheet.get_or_insert_with(|| shell.sheet(vertex, LAYER_REACH * FOLD_RATIO));
                if shell.tris[i].iter().all(|&v| sheet.get(&shell.node[v]).is_none_or(|&along| along >= depth * FOLD_RATIO)) {
                    best = Some((depth, i));
                }
            }
            over[vertex] = best;
        }
        // Only the outermost sheet shows: lifted, a hidden one came out through what hides it.
        for (vertex, &(depth, i)) in over.iter().enumerate().filter_map(|(vertex, fold)| Some((vertex, fold.as_ref()?))) {
            if depth <= FOLD_GAP && !on_neck[vertex] && !shell.tris[i].iter().any(|&v| on_neck[v]) && !shell.tris[i].iter().all(|&v| over[v].is_some()) {
                pins.push(FoldPin { shape: shell.shape, vertex, over: shell.tris[i], outward: shell.outward, depth });
            }
        }
    }
    pins
}

/// An outfit's own cloth runs on, black, under the bare chest in its opening, and pushed off the body it comes out through
/// that chest. Drops the triangles hidden in the source under that skin, or under it, the head's neck and the opening's lapels.
/// Returns the rest that lies partly under skin (shape, triangle).
pub(super) fn drop_cloth_under_skin(nif: &mut NifFile, shapes: &[SkinnedShape], neck: &[[f64; 3]]) -> HashSet<(usize, [usize; 3])> {
    const STEPS: usize = 4;
    /// A coat's front, or the chest over a lining that slants back to the neck, stands this far off it.
    const HIDDEN_REACH: f64 = 6.0;
    /// FO3's neck opening sits 2.2 lower in front than FO4's.
    const NECK_MARGIN: f64 = 2.5;
    /// Lining and chest share their border.
    const SAME: f64 = 0.1;
    let (skin, cloth): (Vec<_>, Vec<_>) = shapes.iter().partition(|shape| super::is_skin_textured(nif, shape));
    let skin: Vec<[[f64; 3]; 3]> = skin.iter().flat_map(|shape| shell(nif, shape.shape).corners).collect();
    let centre = super::centre_of(neck);
    let off_axis = |p: [f64; 3]| (p[0] - centre[0]).hypot(p[1] - centre[1]);
    let neck_radius = neck.iter().map(|&p| off_axis(p)).fold(0.0, f64::max);
    let neck_floor = neck.iter().map(|p| p[2]).fold(f64::MAX, f64::min);
    let in_neck = |p: [f64; 3]| p[2] >= neck_floor - NECK_MARGIN && off_axis(p) <= neck_radius + NECK_MARGIN;
    let mut under = HashSet::new();
    if skin.is_empty() {
        return under;
    }
    let grid = TriangleGrid::new(&skin, HIDDEN_REACH);
    let over: Vec<[[f64; 3]; 3]> = cloth.iter().flat_map(|shape| shell(nif, shape.shape).corners).collect();
    let over_grid = TriangleGrid::new(&over, HIDDEN_REACH);
    let mut scratch = Vec::new();
    for shape in cloth {
        let points: Vec<[f64; 3]> = vertex_views(nif, shape.shape).iter().map(|v| v.position).collect();
        let tris = triangles(&nif.blocks[shape.shape]);
        let mut kept = Vec::with_capacity(tris.len());
        for &t in &tris {
            let corners = t.map(|v| points[v]);
            let Some(n) = unit_normal(&corners, 1.0) else {
                kept.push(t);
                continue;
            };
            let mut covered = |p: [f64; 3], from: f64| {
                grid.candidates(p, &mut scratch).is_some_and(|near| near.iter().any(|&i| lies_over(p, n, &skin[i as usize], from..HIDDEN_REACH)))
            };
            let samples: Vec<([f64; 3], bool, bool)> = (0..=STEPS)
                .flat_map(|i| (0..=STEPS - i).map(move |j| [i, j, STEPS - i - j].map(|w| w as f64 / STEPS as f64)))
                .map(|w| (0..3).fold([0.0; 3], |sum, k| add(sum, scale(corners[k], w[k]))))
                .map(|p| (p, covered(p, LAYER_MIN), covered(p, -SAME)))
                .collect();
            let mut unseen = |p: [f64; 3]| {
                (0..=HIDDEN_REACH as usize).any(|out| in_neck(add(p, scale(n, out as f64))))
                    || over_grid.candidates(p, &mut scratch).is_some_and(|near| near.iter().any(|&i| lies_over(p, n, &over[i as usize], LAYER_MIN..HIDDEN_REACH)))
            };
            let partly = samples.iter().any(|&(_, under_skin, _)| under_skin);
            if partly && samples.iter().all(|&(p, _, at_skin)| at_skin || unseen(p)) {
                continue;
            }
            kept.push(t);
            if partly {
                under.insert((shape.shape, t));
            }
        }
        if kept.len() < tris.len() && !kept.is_empty() {
            let count = NifValue::UInt(kept.len() as u64);
            let block = &mut nif.blocks[shape.shape];
            block.set_field("Triangles", NifValue::Array(kept.iter().map(|t| crate::skin::triangle_value(t.map(|v| v as u32))).collect()));
            for field in ["Num Triangles", "Num Primitives"] {
                if block.get_field(field).is_some() {
                    block.set_field(field, count.clone());
                }
            }
        }
    }
    under
}

/// Whether the way out of the cloth from `p` along `n` leaves through the front of `t` within `reach`.
fn lies_over(p: [f64; 3], n: [f64; 3], t: &[[f64; 3]; 3], reach: std::ops::Range<f64>) -> bool {
    let (ab, ac) = (sub(t[1], t[0]), sub(t[2], t[0]));
    let facing = dot(cross(ab, ac), n);
    if facing <= 1e-9 {
        return false;
    }
    let from = sub(p, t[0]);
    let q = cross(from, n);
    let (v, w) = (-dot(ac, q) / facing, dot(ab, q) / facing);
    let along = -dot(cross(ab, ac), from) / facing;
    v >= 0.0 && w >= 0.0 && v + w <= 1.0 && reach.contains(&along)
}

pub(super) struct CoverPin {
    shape: usize,
    vertex: usize,
    over: usize,
    /// `over`'s outward side when pinned; a conform that bends a flat piece can flip its centroid's.
    outward: f64,
    depth: f64,
    /// `over`'s triangles within `LAYER_REACH` that the vertex lay under; searched whole, the fitted vest could put its chest nearer.
    side: Vec<u32>,
}

/// Signed offset of `p` off triangle `i` of `shell` along its outward normal, and that normal; `None` past the
/// triangle's edge, where `p` is a neighbour, not a layer.
fn layer_offset(p: [f64; 3], shell: &Shell, i: usize) -> Option<(f64, [f64; 3])> {
    let (q, _) = closest_on_triangle(p, &shell.corners[i]);
    let n = unit_normal(&shell.corners[i], shell.outward)?;
    let offset = dot(sub(p, q), n);
    (offset.abs() >= 0.5 * length(sub(p, q))).then_some((offset, n))
}

fn nearest_layer(p: [f64; 3], shell: &Shell, tris: impl Iterator<Item = usize>) -> Option<(f64, [f64; 3])> {
    let (_, nearest) = tris.map(|i| (length(sub(p, closest_on_triangle(p, &shell.corners[i]).0)), i)).min_by(|a, b| a.0.total_cmp(&b.0))?;
    layer_offset(p, shell, nearest)
}

impl CoverPin {
    pub(super) fn vertex(&self) -> (usize, usize) {
        (self.shape, self.vertex)
    }

    pub(super) fn over(&self) -> usize {
        self.over
    }

    pub(super) fn under_own_shape(&self) -> bool {
        self.shape == self.over
    }
}

/// One pin per shape over the vertex, with the depth it lies at.
pub(super) fn pin_covers(nif: &NifFile, shapes: &[SkinnedShape], reach: f64) -> Vec<CoverPin> {
    let shells: Vec<Shell> = shapes.iter().map(|s| shell(nif, s.shape)).filter(|s| !s.tris.is_empty()).collect();
    let grids: Vec<TriangleGrid> = shells.iter().map(|s| TriangleGrid::new(&s.corners, SKIRT_REACH)).collect();
    let mut covers = Vec::new();
    let mut scratch = Vec::new();
    for shape in shapes {
        for (vertex, view) in vertex_views(nif, shape.shape).iter().enumerate() {
            let p = view.position;
            for (s, over) in shells.iter().enumerate() {
                let Some(candidates) = grids[s].candidates(p, &mut scratch) else { continue };
                let sheet = (over.shape == shape.shape && vertex < over.node.len()).then(|| over.sheet(vertex, SKIRT_SHEET_REACH));
                let reach = if sheet.is_some() { SKIRT_REACH } else { reach };
                let near: Vec<(u32, f64)> = candidates
                    .iter()
                    .filter(|&&i| sheet.as_ref().is_none_or(|sheet| !over.tris[i as usize].iter().any(|&v| sheet.contains_key(&over.node[v]))))
                    .map(|&i| (i, length(sub(p, closest_on_triangle(p, &over.corners[i as usize]).0)))).filter(|&(_, d)| d < reach).collect();
                // On a seam shared with the neighbouring shape, not under it. Its own shape's seams are its sheet.
                if sheet.is_none() && near.iter().any(|&(_, d)| d < LAYER_MIN) {
                    continue;
                }
                let side: Vec<u32> = near.iter().map(|&(i, _)| i).filter(|&i| layer_offset(p, over, i as usize).is_some_and(|(o, _)| o <= -LAYER_MIN)).collect();
                if let Some((offset, _)) = nearest_layer(p, over, side.iter().map(|&i| i as usize)) {
                    covers.push(CoverPin { shape: shape.shape, vertex, over: over.shape, outward: over.outward, depth: -offset, side });
                }
            }
        }
    }
    covers
}

pub(super) fn positions(nif: &NifFile, shapes: &[SkinnedShape]) -> HashMap<usize, Vec<[f64; 3]>> {
    shapes.iter().map(|s| (s.shape, vertex_views(nif, s.shape).iter().map(|v| v.position).collect())).collect()
}

/// Moves each covered vertex a conform pushed out through, or up to, the shape over it back under that shape, to its pinned
/// depth (`COVER_GAP` at most under another shape), but no further in than it was `before` the conform. One layer per pass
/// (neck band under bandana under collar). Returns the vertices moved.
pub(super) fn keep_covered(nif: &mut NifFile, shapes: &[SkinnedShape], covers: &[CoverPin], before: &HashMap<usize, Vec<[f64; 3]>>) -> usize {
    const PASSES: usize = 4;
    let mut moved = HashSet::new();
    for _ in 0..PASSES {
        let positions = positions(nif, shapes);
        let mut shells: HashMap<usize, Shell> = HashMap::new();
        let mut sink: HashMap<[i64; 3], [f64; 3]> = HashMap::new();
        for cover in covers {
            let over = shells.entry(cover.over).or_insert_with(|| Shell { outward: cover.outward, ..shell(nif, cover.over) });
            let (Some(&p), Some(&was)) = (positions.get(&cover.shape).and_then(|v| v.get(cover.vertex)), before.get(&cover.shape).and_then(|v| v.get(cover.vertex))) else { continue };
            let Some((offset, n)) = nearest_layer(p, over, cover.side.iter().map(|&i| i as usize).filter(|&i| i < over.corners.len())) else { continue };
            let depth = if cover.under_own_shape() { cover.depth } else { cover.depth.min(COVER_GAP) };
            let need = (offset + depth).min(dot(sub(p, was), n));
            if need > 1e-6 {
                push_node(&mut sink, p, scale(n, -need));
            }
        }
        if sink.is_empty() {
            break;
        }
        moved.extend(move_nodes(nif, shapes, &sink));
    }
    moved.len()
}

fn push_node(pushes: &mut HashMap<[i64; 3], [f64; 3]>, p: [f64; 3], push: [f64; 3]) {
    let entry = pushes.entry(node_key(p)).or_insert([0.0; 3]);
    if length(push) > length(*entry) {
        *entry = push;
    }
}

fn move_nodes(nif: &mut NifFile, shapes: &[SkinnedShape], pushes: &HashMap<[i64; 3], [f64; 3]>) -> HashSet<(usize, usize)> {
    let mut moved = HashSet::new();
    for shape in shapes {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for (vertex, value) in vertices.iter_mut().enumerate() {
            let NifValue::Struct(fields) = value else { continue };
            let Some(value) = fields.get_mut("Vertex") else { continue };
            let Some(p) = super::point(value) else { continue };
            if let Some(&push) = pushes.get(&node_key(p)) {
                set_point(value, add(p, push));
                moved.insert((shape.shape, vertex));
            }
        }
    }
    moved
}

/// Pushes each pinned vertex that sank below its source offset back out, then lifts each fold the cloth under it came out through.
pub(super) fn restore_layers(nif: &mut NifFile, shapes: &[SkinnedShape], pins: &[LayerPin], folds: &[FoldPin]) -> usize {
    let at = positions(nif, shapes);
    let corners = |at: &HashMap<usize, Vec<[f64; 3]>>, shape: usize, t: [usize; 3]| {
        let points = at.get(&shape)?;
        Some([*points.get(t[0])?, *points.get(t[1])?, *points.get(t[2])?])
    };
    let mut pushes = HashMap::new();
    for pin in pins {
        let (Some(t), Some(&p)) = (corners(&at, pin.under, pin.corners), at.get(&pin.shape).and_then(|v| v.get(pin.vertex))) else { continue };
        let Some(n) = unit_normal(&t, pin.outward) else { continue };
        let q = (0..3).fold([0.0; 3], |acc, k| add(acc, scale(t[k], pin.weights[k])));
        let sunk = pin.offset - dot(sub(p, q), n);
        // Farther through its own shape than a layer reaches, the vertex was not squashed onto it (the neck weld lifted it), and
        // pushing it would slide the strap off.
        if pin.shape == pin.under && sunk > LAYER_REACH {
            continue;
        }
        if sunk > 1e-6 {
            push_node(&mut pushes, p, scale(n, sunk));
        }
    }
    let mut moved = move_nodes(nif, shapes, &pushes);
    let at = positions(nif, shapes);
    let mut lifts = HashMap::new();
    // Once: a fold and the cloth under it can share a corner, and repeating the lift creeps the lapel 1.5 sideways.
    for fold in folds {
        let (Some(t), Some(&p)) = (corners(&at, fold.shape, fold.over), at.get(&fold.shape).and_then(|v| v.get(fold.vertex))) else { continue };
        let Some(n) = unit_normal(&t, fold.outward) else { continue };
        let through = dot(sub(p, t[0]), n);
        if through > 0.0 && through <= FOLD_GAP {
            t.iter().for_each(|&corner| push_node(&mut lifts, corner, scale(n, through + fold.depth)));
        }
    }
    moved.extend(move_nodes(nif, shapes, &lifts));
    moved.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape_of(nif: &mut NifFile, points: &[[f32; 3]], tris: &[[u64; 3]]) -> SkinnedShape {
        let id = nif.add_block("BSTriShape", None);
        let vertices = points.iter().map(|p| NifValue::Struct([("Vertex".to_string(), NifValue::Vec3(*p))].into_iter().collect())).collect();
        let tris = tris
            .iter()
            .map(|t| NifValue::Struct([("v1", t[0]), ("v2", t[1]), ("v3", t[2])].into_iter().map(|(k, v)| (k.to_string(), NifValue::UInt(v))).collect()))
            .collect();
        nif.blocks[id].set_field("Vertex Data", NifValue::Array(vertices));
        nif.blocks[id].set_field("Triangles", NifValue::Array(tris));
        SkinnedShape { shape: id, bones: Vec::new() }
    }

    fn z(nif: &NifFile, shape: usize, vertex: usize) -> f32 {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else { panic!() };
        match &vertices[vertex] {
            NifValue::Struct(f) => match f.get("Vertex") {
                Some(NifValue::Vec3(v)) => v[2],
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    fn lift(nif: &mut NifFile, shape: usize, vertices: std::ops::Range<usize>, dz: f32) {
        let Some(NifValue::Array(list)) = nif.blocks[shape].fields.get_mut("Vertex Data") else { panic!() };
        for vertex in &mut list[vertices] {
            let NifValue::Struct(f) = vertex else { panic!() };
            let Some(NifValue::Vec3(v)) = f.get_mut("Vertex") else { panic!() };
            v[2] += dz;
        }
    }

    #[test]
    fn a_layer_pushed_into_by_the_cloth_under_it_keeps_its_source_offset() {
        let mut nif = NifFile::new("fo4");
        // A shirt: a closed box whose top face is at z 0; a bandana 0.8 over its top; a far-off patch.
        let shirt = shape_of(
            &mut nif,
            &[[-5.0, -5.0, -10.0], [5.0, -5.0, -10.0], [5.0, 5.0, -10.0], [-5.0, 5.0, -10.0], [-5.0, -5.0, 0.0], [5.0, -5.0, 0.0], [5.0, 5.0, 0.0], [-5.0, 5.0, 0.0]],
            &[[0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4], [1, 2, 6], [1, 6, 5], [2, 3, 7], [2, 7, 6], [3, 0, 4], [3, 4, 7]],
        );
        let bandana = shape_of(&mut nif, &[[1.0, 1.0, 0.8], [-1.0, 1.0, 3.0], [8.0, 0.0, 0.0]], &[]);
        let pins = pin_layers(&nif, &[shirt.clone(), bandana.clone()]);
        assert_eq!(pins.iter().filter(|p| p.shape == bandana.shape).count(), 1, "only the vertex just over the shirt is a layer");
        let Some(NifValue::Array(vertices)) = nif.blocks[shirt.shape].fields.get_mut("Vertex Data") else { panic!() };
        for vertex in &mut vertices[4..] {
            let NifValue::Struct(f) = vertex else { panic!() };
            let Some(NifValue::Vec3(v)) = f.get_mut("Vertex") else { panic!() };
            v[2] += 0.6;
        }
        assert_eq!(restore_layers(&mut nif, &[shirt, bandana.clone()], &pins, &[]), 1);
        assert!((z(&nif, bandana.shape, 0) - 1.4).abs() < 1e-5, "{}", z(&nif, bandana.shape, 0));
        assert_eq!((z(&nif, bandana.shape, 1), z(&nif, bandana.shape, 2)), (3.0, 0.0));
    }

    #[test]
    fn a_skirt_over_its_own_trousers_keeps_its_offset_but_a_fold_is_no_layer() {
        let mut nif = NifFile::new("fo4");
        // A trouser box with its top at z 0, and joined to its top corner a skirt that runs back over it 1.0 up.
        let mut points: Vec<[f32; 3]> = vec![[-5.0, -5.0, -10.0], [5.0, -5.0, -10.0], [5.0, 5.0, -10.0], [-5.0, 5.0, -10.0], [-5.0, -5.0, 0.0], [5.0, -5.0, 0.0], [5.0, 5.0, 0.0], [-5.0, 5.0, 0.0]];
        let mut tris: Vec<[u64; 3]> = vec![[0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4], [1, 2, 6], [1, 6, 5], [2, 3, 7], [2, 7, 6], [3, 0, 4], [3, 4, 7]];
        // 8, 9 are up the wall from 6 and 7; 10, 11 lie back over the top, the skirt.
        points.extend([[5.0, 5.0, 1.0], [-5.0, 5.0, 1.0], [2.0, 2.0, 1.0], [-2.0, 2.0, 1.0]]);
        tris.extend([[7, 6, 8], [7, 8, 9], [9, 8, 10], [9, 10, 11]]);
        let shape = shape_of(&mut nif, &points, &tris);
        let pins = pin_layers(&nif, &[shape.clone()]);
        let pinned: Vec<usize> = pins.iter().map(|p| p.vertex).collect();
        assert_eq!(pinned, [10, 11], "the skirt far along the mesh; the fold up the wall is the same sheet");
        lift(&mut nif, shape.shape, 4..8, 0.9);
        assert_eq!(restore_layers(&mut nif, std::slice::from_ref(&shape), &pins, &[]), 2);
        assert!((z(&nif, shape.shape, 10) - 1.9).abs() < 1e-5, "{}", z(&nif, shape.shape, 10));

        // A glove's fingers lie over each other the same way, and are no layers whichever of the two is the finger.
        for finger in [10..12, 4..8] {
            let mut nif = NifFile::new("fo4");
            let glove = SkinnedShape { bones: vec!["larm_finger23".to_string()], ..shape_of(&mut nif, &points, &tris) };
            let Some(NifValue::Array(vertices)) = nif.blocks[glove.shape].fields.get_mut("Vertex Data") else { panic!() };
            for vertex in &mut vertices[finger] {
                let NifValue::Struct(f) = vertex else { panic!() };
                f.insert("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0)]));
                f.insert("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0)]));
            }
            assert!(pin_layers(&nif, &[glove]).is_empty());
        }
    }

    #[test]
    fn a_sheet_holds_the_shortest_way_to_every_node_in_reach() {
        const SIDE: usize = 9;
        let mut nif = NifFile::new("fo4");
        let points: Vec<[f32; 3]> = (0..SIDE * SIDE).map(|i| [(i % SIDE) as f32, (i / SIDE) as f32, (i * 7 % 5) as f32 * 0.3]).collect();
        let quads = (0..SIDE * (SIDE - 1)).filter(|i| i % SIDE < SIDE - 1).map(|i| i as u64);
        let tris: Vec<[u64; 3]> = quads.flat_map(|i| [[i, i + 1, i + SIDE as u64], [i + 1, i + 1 + SIDE as u64, i + SIDE as u64]]).collect();
        let shape = shape_of(&mut nif, &points, &tris);
        let shell = shell(&nif, shape.shape);
        for vertex in 0..points.len() {
            let mut shortest = vec![f64::INFINITY; shell.links.len()];
            shortest[shell.node[vertex]] = 0.0;
            for _ in 0..shell.links.len() {
                for (node, links) in shell.links.iter().enumerate() {
                    for &(next, step) in links {
                        shortest[next] = shortest[next].min(shortest[node] + step);
                    }
                }
            }
            let expected: FxHashMap<usize, f64> = shortest.into_iter().enumerate().filter(|&(_, d)| d < SHEET_REACH).collect();
            assert_eq!(shell.sheet(vertex, SHEET_REACH), expected);
        }
    }

    #[test]
    fn a_flat_fold_is_lifted_over_the_cloth_that_came_through_it() {
        let points = [[-2.0, -2.0, 0.0], [2.0, -2.0, 0.0], [2.0, 2.0, 0.0], [-2.0, 2.0, 0.0], [0.0, 0.0, 0.0], [-3.0, -3.0, 0.1], [9.0, -3.0, 0.1], [-3.0, 9.0, 0.1]];
        let tris = [[0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4], [5, 6, 7]];
        // Still under, through by 0.15, through by more than a flat fold's gap.
        for (rise, lapel) in [(0.05, 0.1), (0.25, 0.35), (0.6, 0.1)] {
            let mut nif = NifFile::new("fo4");
            let coat = [shape_of(&mut nif, &points, &tris)];
            let folds = pin_folds(&nif, &coat);
            assert!(folds.iter().any(|f| f.vertex == 4));
            lift(&mut nif, coat[0].shape, 4..5, rise);
            restore_layers(&mut nif, &coat, &[], &folds);
            for corner in 5..8 {
                assert!((z(&nif, coat[0].shape, corner) - lapel).abs() < 1e-5, "rise {rise}: {}", z(&nif, coat[0].shape, corner));
            }
            assert!((z(&nif, coat[0].shape, 4) - rise).abs() < 1e-5, "the cloth under it stays");
        }

        // Under a third sheet the lapel is hidden, and lifted would come out through it.
        let mut nif = NifFile::new("fo4");
        let hidden: Vec<_> = points.into_iter().chain([[-9.0, -9.0, 1.0], [40.0, -9.0, 1.0], [-9.0, 40.0, 1.0]]).collect();
        let coat = shape_of(&mut nif, &hidden, &tris.into_iter().chain([[8, 9, 10]]).collect::<Vec<_>>());
        assert!(pin_folds(&nif, &[coat]).is_empty());

        let mut nif = NifFile::new("fo4");
        let mut coat = shape_of(&mut nif, &points, &tris);
        coat.bones = vec!["neck1".to_string()];
        let Some(NifValue::Array(vertices)) = nif.blocks[coat.shape].fields.get_mut("Vertex Data") else { panic!() };
        let NifValue::Struct(f) = &mut vertices[5] else { panic!() };
        f.insert("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0)]));
        f.insert("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0)]));
        assert!(pin_folds(&nif, &[coat]).is_empty());
    }

    #[test]
    fn cloth_a_conform_pushed_through_the_layer_over_it_goes_back_under_and_the_cover_stays() {
        let mut nif = NifFile::new("fo4");
        // A collar: a closed box whose top face is at z 0, over three bandana vertices.
        let collar = shape_of(
            &mut nif,
            &[[-5.0, -5.0, -10.0], [5.0, -5.0, -10.0], [5.0, 5.0, -10.0], [-5.0, 5.0, -10.0], [-5.0, -5.0, 0.0], [5.0, -5.0, 0.0], [5.0, 5.0, 0.0], [-5.0, 5.0, 0.0]],
            &[[0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4], [1, 2, 6], [1, 6, 5], [2, 3, 7], [2, 7, 6], [3, 0, 4], [3, 4, 7]],
        );
        let bandana = shape_of(&mut nif, &[[1.0, -1.0, -0.5], [-1.0, 1.0, -0.05], [2.0, 2.0, -0.5]], &[]);
        let shapes = [collar.clone(), bandana.clone()];
        let covers = pin_covers(&nif, &shapes, LAYER_REACH);
        assert_eq!(covers.iter().filter(|c| c.shape == bandana.shape).count(), 3);
        let before = positions(&nif, &shapes);
        for (vertex, dz) in [(0, 1.2), (1, 0.55), (2, 0.2)] {
            lift(&mut nif, bandana.shape, vertex..vertex + 1, dz);
        }
        assert_eq!(keep_covered(&mut nif, &shapes, &covers, &before), 2);
        let bandana_z = [0, 1, 2].map(|v| (z(&nif, bandana.shape, v) * 1e4).round() / 1e4);
        assert_eq!(bandana_z, [-COVER_GAP as f32, -0.05, -0.3], "back under, at most as deep as before; the one still under stays");
        assert!((4..8).all(|v| z(&nif, collar.shape, v) == 0.0), "the collar stays put");
    }

    #[test]
    fn black_lining_under_a_bare_chest_goes_and_the_cloth_running_past_it_stays() {
        let mut nif = NifFile::new("fo4");
        let square = |half: f32, z: f32| [[-half, -half, z], [half, -half, z], [half, half, z], [-half, half, z]];
        let chest = shape_of(&mut nif, &square(5.0, 0.0), &[[0, 1, 2], [0, 2, 3]]);
        let set = nif.add_block("BSShaderTextureSet", None);
        nif.blocks[set].set_field("Textures", NifValue::Array(vec![NifValue::String(r"textures\characters\female\UpperBodyFemale.dds".into())]));
        let shader = nif.add_block("BSLightingShaderProperty", None);
        nif.blocks[shader].set_field("Texture Set", NifValue::Ref(set as i32));
        nif.blocks[chest.shape].set_field("Shader Property", NifValue::Ref(shader as i32));
        // Vertices 0..4 the lining under the chest, 4..7 a front that starts under it and runs past its hem.
        let points: Vec<_> = square(4.0, -1.0).into_iter().chain([[-4.0, -4.0, -1.0], [4.0, -20.0, -1.0], [4.0, -4.0, -1.0]]).collect();
        let coat = shape_of(&mut nif, &points, &[[0, 1, 2], [0, 2, 3], [4, 5, 6]]);
        let neck = [[-1.0, 0.0, 90.0], [1.0, 0.0, 90.0], [0.0, 1.0, 90.0]];
        let partly = drop_cloth_under_skin(&mut nif, &[chest.clone(), coat.clone()], &neck);
        assert_eq!(triangles(&nif.blocks[coat.shape]), [[4, 5, 6]]);
        assert_eq!(partly, HashSet::from([(coat.shape, [4, 5, 6])]), "never a layer the chest is tucked behind");
        assert_eq!(triangles(&nif.blocks[chest.shape]).len(), 2);
    }
}
