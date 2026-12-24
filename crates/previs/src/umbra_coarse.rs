//! CK's clustering of leaf cells into the cells of a coarse tile (mode 6, `0x18bd770`).
//!
//! It starts with everything connected in one cluster and splits where that hides something. Sample sight lines cross
//! the tile (`0x18b8080`); those whose ends do not see each other through the leaf cells should not see each other
//! through the clusters either. Each split is the one, at a plane of the leaf portals, that stops the most of these
//! false views, and splitting ends when no split stops enough of them. Clusters are unions of leaf cells with covering
//! portals, so a coarse tile never hides more than its leaves.

use std::collections::{BTreeMap, BTreeSet};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::umbra_hierarchy::{Rect, reduce_rects};

/// A leaf cell's portal, in world units.
pub(crate) struct CellPortal {
    /// The cell behind it, `None` when that lies outside the tile.
    pub target: Option<u32>,
    pub face: u8,
    pub plane: f32,
    pub rect: Rect,
}

type Point = [f64; 3];
type Bits = Vec<u64>;

/// Rays per area of `p` squared on the sphere around the tile.
const RAY_DENSITY: f64 = 20.0;

fn halton(mut index: u64, base: u64) -> f64 {
    let (mut value, mut step) = (0.0, 1.0);
    while index > 0 {
        step /= base as f64;
        value += step * (index % base) as f64;
        index /= base;
    }
    value
}

struct Ray {
    ends: [Point; 2],
    faces: [u8; 2],
}

/// CK's sample sight lines through a box, clipped to it, and the number of false views a split has to stop.
fn sample_rays(lo: [f32; 3], hi: [f32; 3], p: f64) -> (Vec<Ray>, u32) {
    let (lo, hi) = (lo.map(f64::from), hi.map(f64::from));
    let radius = (0..3).map(|a| (hi[a] - lo[a]).powi(2)).sum::<f64>().sqrt() * 0.5 * 1.0001;
    let area = 4.0 * std::f64::consts::PI * radius * radius;
    let count = (area / (p * p) * RAY_DENSITY).ceil().clamp(1e4, 1e6);
    let mut rays = Vec::new();
    for i in 0..count as u64 {
        let z = 2.0 * (i as f64 + 0.5) / count - 1.0;
        let (sin, cos) = (std::f64::consts::TAU * halton(i + 1, 2)).sin_cos();
        let rho = (1.0 - z * z).sqrt();
        let d = [cos * rho, sin * rho, z];
        // Two directions across `d`, the first in the plane that leaves out its smallest axis.
        let least = (0..3).min_by(|&a, &b| d[a].abs().total_cmp(&d[b].abs())).unwrap();
        let (b, c) = ((least + 1) % 3, (least + 2) % 3);
        let length = (d[b] * d[b] + d[c] * d[c]).sqrt();
        let mut u = [0.0; 3];
        (u[b], u[c]) = (-d[c] / length, d[b] / length);
        let v = [d[1] * u[2] - d[2] * u[1], d[2] * u[0] - d[0] * u[2], d[0] * u[1] - d[1] * u[0]];
        let (sin, cos) = (std::f64::consts::TAU * halton(i + 1, 3)).sin_cos();
        let off = halton(i + 1, 5).sqrt();
        let middle: Point = std::array::from_fn(|a| (lo[a] + hi[a]) * 0.5 + radius * off * (v[a] * cos + u[a] * sin));
        let from: Point = std::array::from_fn(|a| middle[a] - radius * d[a]);
        let (mut near, mut far, mut faces) = (f64::NEG_INFINITY, f64::INFINITY, [0u8; 2]);
        for a in 0..3 {
            let step = 2.0 * radius * d[a];
            let back = step < 0.0;
            let (t0, t1) = ((lo[a] - from[a]) / step, (hi[a] - from[a]) / step);
            let (t0, t1) = if back { (t1, t0) } else { (t0, t1) };
            if t0 > near {
                (near, faces[0]) = (t0, 2 * a as u8 + u8::from(back));
            }
            if t1 < far {
                (far, faces[1]) = (t1, 2 * a as u8 + u8::from(!back));
            }
        }
        if near < far && near > 0.0 && far < 1.0 {
            let at = |t: f64| std::array::from_fn(|a| (from[a] + 2.0 * radius * d[a] * t).clamp(lo[a], hi[a]));
            rays.push(Ray { ends: [at(near), at(far)], faces });
        }
    }
    (rays, (p * p / area * count).ceil() as u32 + 1)
}

fn in_rect(rect: &Rect, u: f64, v: f64) -> bool {
    f64::from(rect.0[0]) <= u && u <= f64::from(rect.1[0]) && f64::from(rect.0[1]) <= v && v <= f64::from(rect.1[1])
}

fn crosses(ray: &Ray, axis: usize, plane: f32, rect: &Rect) -> bool {
    let [e, f] = &ray.ends;
    let (from, to) = (e[axis] - f64::from(plane), f[axis] - f64::from(plane));
    if from * to >= 0.0 {
        return false;
    }
    let t = from / (from - to);
    let at = |a: usize| e[a] + t * (f[a] - e[a]);
    in_rect(rect, at((axis + 1) % 3), at((axis + 2) % 3))
}

fn set(bits: &mut Bits, i: usize) {
    bits[i >> 6] |= 1 << (i & 63);
}

fn ones(bits: &[u64]) -> u32 {
    bits.iter().map(|w| w.count_ones()).sum()
}

fn find(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        parent[i as usize] = parent[parent[i as usize] as usize];
        i = parent[i as usize];
    }
    i
}

/// A joint of two clusters and the rays its rects let through.
struct Link {
    ends: [u32; 2],
    passes: Bits,
}

struct Splitter<'a> {
    portals: &'a [Vec<CellPortal>],
    boxes: Vec<([f32; 3], [f32; 3])>,
    rays: Vec<Ray>,
    ends: Vec<[u32; 2]>,
    cost: f32,
}

/// A way to split a cluster.
type Parts = Vec<Vec<u32>>;

impl Splitter<'_> {
    /// The parts of `cells` still joined when the portals `cut` picks are gone, by first cell.
    fn parts(&self, cells: &[u32], cut: impl Fn(usize, f32) -> bool) -> Parts {
        let slot: FxHashMap<u32, u32> = cells.iter().enumerate().map(|(k, &c)| (c, k as u32)).collect();
        let mut parent: Vec<u32> = (0..cells.len() as u32).collect();
        for (k, &c) in cells.iter().enumerate() {
            for p in &self.portals[c as usize] {
                let Some(&other) = p.target.and_then(|t| slot.get(&t)) else { continue };
                if !cut(usize::from(p.face >> 1), p.plane) {
                    let (a, b) = (find(&mut parent, k as u32), find(&mut parent, other));
                    parent[a.max(b) as usize] = a.min(b);
                }
            }
        }
        let mut out: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (k, &c) in cells.iter().enumerate() {
            out.entry(find(&mut parent, k as u32)).or_default().push(c);
        }
        out.into_values().collect()
    }

    /// Cuts a cluster at a plane. Cells reaching across it are cut out as a block.
    fn split(&self, cells: &[u32], axis: usize, plane: f32) -> Parts {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for (l, h) in cells.iter().map(|&c| &self.boxes[c as usize]).filter(|(l, h)| l[axis] < plane && plane < h[axis]) {
            lo = std::array::from_fn(|a| lo[a].min(l[a]));
            hi = std::array::from_fn(|a| hi[a].max(h[a]));
        }
        self.parts(cells, |a, p| a == axis && p == plane || p == lo[a] || p == hi[a])
    }

    fn splits(&self, cells: &[u32]) -> Vec<Parts> {
        let planes: BTreeSet<(usize, i64)> = cells
            .iter()
            .flat_map(|&c| &self.portals[c as usize])
            .filter(|p| p.target.is_some())
            .map(|p| (usize::from(p.face >> 1), i64::from(p.plane.to_bits())))
            .collect();
        let mut seen = FxHashSet::default();
        planes
            .into_iter()
            .map(|(axis, bits)| self.split(cells, axis, f32::from_bits(bits as u32)))
            .filter(|parts| parts.len() > 1 && seen.insert(parts.clone()))
            .collect()
    }

    /// The links from `cells` to the clusters around them, by `label`.
    fn links(&self, cells: &[u32], label: &[u32]) -> Vec<Link> {
        let own = label[cells[0] as usize];
        let mut rects: BTreeMap<(u32, usize, u32), Vec<Rect>> = BTreeMap::new();
        for p in cells.iter().flat_map(|&c| &self.portals[c as usize]) {
            if let Some(other) = p.target.map(|t| label[t as usize]).filter(|&l| l != own) {
                let list = rects.entry((other, usize::from(p.face >> 1), p.plane.to_bits())).or_default();
                if !list.contains(&p.rect) {
                    list.push(p.rect);
                }
            }
        }
        let mut out: Vec<Link> = Vec::new();
        for ((other, axis, plane), list) in rects {
            if out.last().is_none_or(|l| l.ends[1] != other) {
                out.push(Link { ends: [own, other], passes: vec![0; self.rays.len().div_ceil(64)] });
            }
            let passes = &mut out.last_mut().unwrap().passes;
            for rect in reduce_rects(&list, self.cost) {
                for (i, _) in self.rays.iter().enumerate().filter(|(_, ray)| crosses(ray, axis, f32::from_bits(plane), &rect)) {
                    set(passes, i);
                }
            }
        }
        out
    }

    /// Which of the rays in `only` get from end to end through the clusters, and which clusters each ray reaches.
    fn spread(&self, links: &[&Link], label: &[u32], clusters: usize, only: Option<&Bits>) -> (Bits, Vec<Bits>) {
        let words = self.rays.len().div_ceil(64);
        let mut reach = vec![vec![0u64; words]; clusters];
        let wanted = |i: usize| only.is_none_or(|o| o[i >> 6] >> (i & 63) & 1 == 1);
        for (i, ends) in self.ends.iter().enumerate().filter(|(i, _)| wanted(*i)) {
            set(&mut reach[label[ends[0] as usize] as usize], i);
        }
        let mut changed = true;
        while changed {
            changed = false;
            for link in links {
                let [a, b] = link.ends.map(|e| e as usize);
                for (w, passes) in link.passes.iter().enumerate() {
                    let both = (reach[a][w] | reach[b][w]) & passes;
                    changed |= both & !(reach[a][w] & reach[b][w]) != 0;
                    reach[a][w] |= both;
                    reach[b][w] |= both;
                }
            }
        }
        let mut arrived = vec![0u64; words];
        for (i, ends) in self.ends.iter().enumerate() {
            if reach[label[ends[1] as usize] as usize][i >> 6] >> (i & 63) & 1 == 1 {
                set(&mut arrived, i);
            }
        }
        (arrived, reach)
    }
}

/// The cluster of each leaf cell of the tile `lo..hi`, numbered from 0 by first cell. `portals` holds each cell's
/// portals without its doors: cells only a door joins stay apart.
pub(crate) fn cluster_cells(lo: [f32; 3], hi: [f32; 3], p: f32, portals: &[Vec<CellPortal>]) -> Vec<u32> {
    let boxes = portals
        .iter()
        .map(|list| {
            list.iter().filter(|p| p.target.is_some()).fold(([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]), |(mut lo, mut hi), p| {
                let axis = usize::from(p.face >> 1);
                for (a, l, h) in [(axis, p.plane, p.plane), ((axis + 1) % 3, p.rect.0[0], p.rect.1[0]), ((axis + 2) % 3, p.rect.0[1], p.rect.1[1])] {
                    (lo[a], hi[a]) = (lo[a].min(l), hi[a].max(h));
                }
                (lo, hi)
            })
        })
        .collect();
    let (mut rays, enough) = sample_rays(lo, hi, f64::from(p));
    let mut exits: [Vec<(Rect, u32)>; 6] = Default::default();
    for (c, list) in portals.iter().enumerate() {
        for p in list.iter().filter(|p| p.target.is_none()) {
            exits[usize::from(p.face)].push((p.rect, c as u32));
        }
    }
    let mut ends = Vec::new();
    let (mut seen, mut stack) = (vec![0u32; portals.len()], Vec::new());
    let mut round = 0;
    rays.retain(|ray| {
        let cell = |end: usize| {
            let axis = usize::from(ray.faces[end] >> 1);
            let (u, v) = (ray.ends[end][(axis + 1) % 3], ray.ends[end][(axis + 2) % 3]);
            exits[usize::from(ray.faces[end])].iter().find(|(rect, _)| in_rect(rect, u, v)).map(|&(_, c)| c)
        };
        let (Some(from), Some(to)) = (cell(0), cell(1)) else { return false };
        round += 1;
        stack.clear();
        stack.push(from);
        seen[from as usize] = round;
        while let Some(c) = stack.pop() {
            if c == to {
                return false;
            }
            for p in &portals[c as usize] {
                let Some(t) = p.target.filter(|&t| seen[t as usize] != round) else { continue };
                if crosses(ray, usize::from(p.face >> 1), p.plane, &p.rect) {
                    seen[t as usize] = round;
                    stack.push(t);
                }
            }
        }
        ends.push([from, to]);
        true
    });
    let tile = Splitter { portals, boxes, rays, ends, cost: 0.5 * p * p };
    let all: Vec<u32> = (0..portals.len() as u32).collect();
    let mut clusters = tile.parts(&all, |_, _| false);
    let mut label = vec![0u32; portals.len()];
    let name = |label: &mut [u32], cells: &[u32], id: usize| cells.iter().for_each(|&c| label[c as usize] = id as u32);
    for (id, cells) in clusters.iter().enumerate() {
        name(&mut label, cells, id);
    }
    let mut links: Vec<Link> = Vec::new();
    let mut splits: Vec<Option<Vec<Parts>>> = clusters.iter().map(|_| None).collect();
    while tile.rays.len() >= enough as usize {
        let (arrived, reach) = tile.spread(&links.iter().collect::<Vec<_>>(), &label, clusters.len(), None);
        let mut charged: Vec<(u32, usize, Bits)> = reach
            .into_iter()
            .enumerate()
            .map(|(id, reach)| {
                let views: Bits = reach.iter().zip(&arrived).map(|(r, a)| r & a).collect();
                (ones(&views), id, views)
            })
            .collect();
        charged.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut best: Option<(usize, Parts)> = None;
        let mut most = enough - 1;
        for (count, id, views) in charged {
            if count <= most {
                break;
            }
            let cells = std::mem::take(&mut clusters[id]);
            let around: Vec<&Link> = links.iter().filter(|l| !l.ends.contains(&(id as u32))).collect();
            for parts in splits[id].get_or_insert_with(|| tile.splits(&cells)) {
                let ids: Vec<usize> = (0..parts.len()).map(|k| if k == 0 { id } else { clusters.len() + k - 1 }).collect();
                for (part, &new) in parts.iter().zip(&ids) {
                    name(&mut label, part, new);
                }
                let own: Vec<Link> = parts.iter().flat_map(|part| tile.links(part, &label)).collect();
                let through: Vec<&Link> = around.iter().copied().chain(&own).collect();
                let (still, _) = tile.spread(&through, &label, clusters.len() + parts.len() - 1, Some(&views));
                let stopped = count - ones(&still);
                if stopped > most {
                    most = stopped;
                    best = Some((id, parts.clone()));
                }
            }
            name(&mut label, &cells, id);
            clusters[id] = cells;
        }
        let Some((id, parts)) = best else { break };
        links.retain(|l| !l.ends.contains(&(id as u32)));
        let first = clusters.len();
        let mut ids = vec![id];
        for (k, part) in parts.into_iter().enumerate() {
            if k == 0 {
                clusters[id] = part;
                splits[id] = None;
            } else {
                ids.push(first + k - 1);
                name(&mut label, &part, first + k - 1);
                clusters.push(part);
                splits.push(None);
            }
        }
        for id in ids {
            links.extend(tile.links(&clusters[id], &label));
        }
    }
    let mut order = vec![u32::MAX; clusters.len()];
    let mut next = 0;
    label
        .into_iter()
        .map(|id| {
            let slot = &mut order[id as usize];
            if *slot == u32::MAX {
                *slot = next;
                next += 1;
            }
            *slot
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: f32 = 2048.0;

    /// Two cells, low and high in x, that meet at the middle plane in `opening` (y, z) and are open to the tile's other
    /// sides.
    fn halves(opening: Rect) -> Vec<Vec<CellPortal>> {
        let half = EDGE / 2.0;
        [0u32, 1]
            .into_iter()
            .map(|c| {
                let (lo, hi) = if c == 0 { (0.0, half) } else { (half, EDGE) };
                let side = |face: u8, plane: f32, rect: Rect| CellPortal { target: None, face, plane, rect };
                vec![
                    CellPortal { target: Some(1 - c), face: u8::from(c == 0), plane: half, rect: opening },
                    side(c as u8, if c == 0 { 0.0 } else { EDGE }, ([0.0; 2], [EDGE; 2])),
                    side(2, 0.0, ([0.0, lo], [EDGE, hi])),
                    side(3, EDGE, ([0.0, lo], [EDGE, hi])),
                    side(4, 0.0, ([lo, 0.0], [hi, EDGE])),
                    side(5, EDGE, ([lo, 0.0], [hi, EDGE])),
                ]
            })
            .collect()
    }

    fn cluster(portals: &[Vec<CellPortal>]) -> Vec<u32> {
        cluster_cells([0.0; 3], [EDGE; 3], EDGE / 4.0, portals)
    }

    #[test]
    fn cells_split_only_where_that_hides_something() {
        assert_eq!(cluster(&halves(([0.0; 2], [EDGE; 2]))), [0, 0], "an open border hides nothing");
        assert_eq!(cluster(&halves(([0.0; 2], [64.0; 2]))), [0, 1], "a wall with a small hole does");
    }

    #[test]
    fn unconnected_cells_never_share_a_cluster() {
        let mut portals = halves(([0.0; 2], [EDGE; 2]));
        for list in &mut portals {
            list.remove(0);
        }
        assert_eq!(cluster(&portals), [0, 1]);
    }
}
