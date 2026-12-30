//! CK's clustering of leaf cells into the cells of a coarse tile (mode 6, `0x18bd770`).
//!
//! It starts with everything connected in one cluster and splits where that hides something. Sample sight lines cross
//! the tile (`0x18b8080`); those whose ends do not see each other through the leaf cells should not see each other
//! through the clusters either. Each split is the one, at a plane of the leaf portals, that stops the most of these
//! false views, and splitting ends when no split stops enough of them. Clusters are unions of leaf cells with covering
//! portals, so a coarse tile never hides more than its leaves.

use std::collections::{BTreeMap, BTreeSet};

use rayon::prelude::*;
use rustc_hash::FxHashSet;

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

/// A portal between two cells of a cluster, by their places in it.
type Inner = (u32, u32, u8, u32);

impl Splitter<'_> {
    /// Each leaf cell's place in `cells`, `u32::MAX` for those not in it.
    fn places(&self, cells: &[u32]) -> Vec<u32> {
        let mut place = vec![u32::MAX; self.portals.len()];
        for (k, &c) in cells.iter().enumerate() {
            place[c as usize] = k as u32;
        }
        place
    }

    fn inner(&self, cells: &[u32]) -> Vec<Inner> {
        let place = self.places(cells);
        let mut out: Vec<Inner> = Vec::new();
        for (k, &c) in cells.iter().enumerate() {
            for p in &self.portals[c as usize] {
                if let Some(other) = p.target.map(|t| place[t as usize]).filter(|&o| o != u32::MAX) {
                    let k = k as u32;
                    out.push((k.min(other), k.max(other), p.face >> 1, p.plane.to_bits()));
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The parts of `cells` still joined when the portals `cut` picks are gone, by first cell.
    fn parts(&self, cells: &[u32], inner: &[Inner], cut: impl Fn(usize, f32) -> bool) -> Parts {
        let mut parent: Vec<u32> = (0..cells.len() as u32).collect();
        for &(a, b, axis, plane) in inner {
            if !cut(usize::from(axis), f32::from_bits(plane)) {
                let (a, b) = (find(&mut parent, a), find(&mut parent, b));
                parent[a.max(b) as usize] = a.min(b);
            }
        }
        // A part's root is its first cell, so parts come up in order.
        let mut slot = vec![0u32; cells.len()];
        let mut out: Parts = Vec::new();
        for (k, &c) in cells.iter().enumerate() {
            let root = find(&mut parent, k as u32) as usize;
            if root == k {
                slot[k] = out.len() as u32;
                out.push(Vec::new());
            }
            out[slot[root] as usize].push(c);
        }
        out
    }

    /// Cuts a cluster at a plane. Cells reaching across it are cut out as a block.
    fn split(&self, cells: &[u32], inner: &[Inner], axis: usize, plane: f32) -> Parts {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for (l, h) in cells.iter().map(|&c| &self.boxes[c as usize]).filter(|(l, h)| l[axis] < plane && plane < h[axis]) {
            lo = std::array::from_fn(|a| lo[a].min(l[a]));
            hi = std::array::from_fn(|a| hi[a].max(h[a]));
        }
        self.parts(cells, inner, |a, p| a == axis && p == plane || p == lo[a] || p == hi[a])
    }

    fn splits(&self, cells: &[u32]) -> Vec<Parts> {
        let planes: BTreeSet<(usize, i64)> = cells
            .iter()
            .flat_map(|&c| &self.portals[c as usize])
            .filter(|p| p.target.is_some())
            .map(|p| (usize::from(p.face >> 1), i64::from(p.plane.to_bits())))
            .collect();
        let inner = self.inner(cells);
        let mut split: Vec<Parts> = planes
            .into_par_iter()
            .map(|(axis, bits)| self.split(cells, &inner, axis, f32::from_bits(bits as u32)))
            .filter(|parts| parts.len() > 1)
            .collect();
        let mut seen = FxHashSet::default();
        let new: Vec<bool> = split.iter().map(|parts| seen.insert(parts)).collect();
        let mut new = new.into_iter();
        split.retain(|_| new.next().unwrap());
        split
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

    /// Which rays get from end to end through the clusters, and which clusters each ray reaches.
    fn spread(&self, links: &[Link], label: &[u32], clusters: usize) -> (Bits, Vec<Bits>) {
        let words = self.rays.len().div_ceil(64);
        let mut reach = vec![vec![0u64; words]; clusters];
        for (i, ends) in self.ends.iter().enumerate() {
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

    /// Cluster `id` lifted out of the graph, with the rays of `views` spread through all the others.
    fn lift(&self, id: u32, cells: &[u32], views: &Bits, links: &[Link], label: &[u32], clusters: usize) -> Lifted<'_> {
        let mut views: Vec<u32> = (0..self.rays.len() as u32).filter(|&i| views[i as usize >> 6] >> (i & 63) & 1 == 1).collect();
        let mut nodes = Nodes { slot: vec![u32::MAX; clusters], count: 0 };
        let (mut around, mut reach) = self.spread_around(id, &views, links, label, &mut nodes);
        // A ray that arrives without the cluster arrives however it is split.
        let words = views.len().div_ceil(64);
        let before = views.len();
        let mut k = 0;
        views.retain(|&i| {
            let end = label[self.ends[i as usize][1] as usize];
            let arrived = end != id && reach[nodes.slot[end as usize] as usize * words + (k >> 6)] >> (k & 63) & 1 == 1;
            k += 1;
            !arrived
        });
        if views.len() < before {
            nodes = Nodes { slot: vec![u32::MAX; clusters], count: 0 };
            (around, reach) = self.spread_around(id, &views, links, label, &mut nodes);
        }
        let place = self.places(cells);
        let mut joints = Vec::new();
        for (from, &c) in cells.iter().enumerate() {
            for p in &self.portals[c as usize] {
                let Some(target) = p.target else { continue };
                let to = match place[target as usize] {
                    u32::MAX => Side::Node(nodes.of(label[target as usize])),
                    k => Side::Cell(k),
                };
                joints.push(Joint { from: from as u32, to, axis: p.face >> 1, plane: p.plane, rect: p.rect });
            }
        }
        reach.resize(nodes.count as usize * views.len().div_ceil(64), 0);
        let ends = views
            .iter()
            .map(|&i| {
                self.ends[i as usize].map(|c| match place[c as usize] {
                    u32::MAX => Side::Node(nodes.slot[label[c as usize] as usize]),
                    k => Side::Cell(k),
                })
            })
            .collect();
        Lifted { tile: self, place, size: cells.len(), views, ends, joints, around, reach, nodes: nodes.count }
    }

    /// The links between clusters other than `id` that pass any of `views`, and what those rays reach through them,
    /// both with one bit per entry of `views`.
    fn spread_around(&self, id: u32, views: &[u32], links: &[Link], label: &[u32], nodes: &mut Nodes) -> (Vec<Link>, Bits) {
        let words = views.len().div_ceil(64);
        let mut around = Vec::new();
        for link in links.iter().filter(|l| !l.ends.contains(&id)) {
            let mut passes = vec![0u64; words];
            for (k, &i) in views.iter().enumerate() {
                passes[k >> 6] |= (link.passes[i as usize >> 6] >> (i & 63) & 1) << (k & 63);
            }
            if passes.iter().any(|&w| w != 0) {
                around.push(Link { ends: link.ends.map(|e| nodes.of(e)), passes });
            }
        }
        let ends: Vec<[Option<u32>; 2]> =
            views.iter().map(|&i| self.ends[i as usize].map(|c| Some(label[c as usize]).filter(|&l| l != id).map(|l| nodes.of(l)))).collect();
        let mut reach = vec![0u64; nodes.count as usize * words];
        for (k, [start, _]) in ends.iter().enumerate() {
            if let Some(node) = start {
                reach[*node as usize * words + (k >> 6)] |= 1 << (k & 63);
            }
        }
        flood(&mut reach, words, &[&around]);
        (around, reach)
    }
}

/// Dense numbers for the clusters around a lifted one, by cluster.
struct Nodes {
    slot: Vec<u32>,
    count: u32,
}

impl Nodes {
    fn of(&mut self, cluster: u32) -> u32 {
        let slot = &mut self.slot[cluster as usize];
        if *slot == u32::MAX {
            *slot = self.count;
            self.count += 1;
        }
        *slot
    }
}

#[derive(Clone, Copy)]
enum Side {
    /// A cell of the lifted cluster, by its place in it.
    Cell(u32),
    /// A cluster around it.
    Node(u32),
}

struct Joint {
    from: u32,
    to: Side,
    axis: u8,
    plane: f32,
    rect: Rect,
}

/// A cluster taken out of the graph to try its splits, and the rays only it can let through.
struct Lifted<'a> {
    tile: &'a Splitter<'a>,
    place: Vec<u32>,
    size: usize,
    views: Vec<u32>,
    ends: Vec<[Side; 2]>,
    joints: Vec<Joint>,
    around: Vec<Link>,
    reach: Bits,
    nodes: u32,
}

impl Lifted<'_> {
    /// How many of the rays no longer arrive with the cluster split into `parts`.
    fn stopped(&self, parts: &Parts) -> u32 {
        let mut part = vec![0u32; self.size];
        for (n, cells) in parts.iter().enumerate() {
            cells.iter().for_each(|c| part[self.place[*c as usize] as usize] = n as u32);
        }
        let node = |side: Side| match side {
            Side::Cell(k) => self.nodes + part[k as usize],
            Side::Node(node) => node,
        };
        let mut crossing: Vec<((u32, u32, u8, u32), Rect)> = self
            .joints
            .iter()
            .map(|j| ((node(Side::Cell(j.from)), node(j.to), j.axis, j.plane.to_bits()), j.rect))
            .filter(|((from, to, ..), _)| from != to)
            .collect();
        // Stable: `reduce_rects` breaks ties by the rects' order.
        crossing.sort_by_key(|(key, _)| *key);
        let words = self.views.len().div_ceil(64);
        let mut own: Vec<Link> = Vec::new();
        let mut rects: Vec<Rect> = Vec::new();
        for group in crossing.chunk_by(|a, b| a.0 == b.0) {
            let (from, to, axis, plane) = group[0].0;
            rects.clear();
            for (_, rect) in group {
                if !rects.contains(rect) {
                    rects.push(*rect);
                }
            }
            let mut passes = vec![0u64; words];
            for rect in reduce_rects(&rects, self.tile.cost) {
                for (k, &i) in self.views.iter().enumerate() {
                    passes[k >> 6] |= u64::from(crosses(&self.tile.rays[i as usize], usize::from(axis), f32::from_bits(plane), &rect)) << (k & 63);
                }
            }
            if passes.iter().any(|&w| w != 0) {
                own.push(Link { ends: [from, to], passes });
            }
        }
        let mut reach = self.reach.clone();
        reach.resize((self.nodes as usize + parts.len()) * words, 0);
        for (k, [start, _]) in self.ends.iter().enumerate() {
            reach[node(*start) as usize * words + (k >> 6)] |= 1 << (k & 63);
        }
        flood(&mut reach, words, &[&own, &self.around]);
        self.ends.iter().enumerate().filter(|(k, [_, end])| reach[node(*end) as usize * words + (k >> 6)] >> (k & 63) & 1 == 0).count() as u32
    }
}

/// Spreads the rays in `reach` (`words` per node) through `links` until nothing changes.
fn flood(reach: &mut Bits, words: usize, links: &[&[Link]]) {
    let mut changed = true;
    while changed {
        changed = false;
        for link in links.iter().copied().flatten() {
            let [a, b] = link.ends.map(|e| e as usize * words);
            for (w, passes) in link.passes.iter().enumerate() {
                let both = (reach[a + w] | reach[b + w]) & passes;
                changed |= both & !(reach[a + w] & reach[b + w]) != 0;
                reach[a + w] |= both;
                reach[b + w] |= both;
            }
        }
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
    let mut clusters = tile.parts(&all, &tile.inner(&all), |_, _| false);
    let mut label = vec![0u32; portals.len()];
    let name = |label: &mut [u32], cells: &[u32], id: usize| cells.iter().for_each(|&c| label[c as usize] = id as u32);
    for (id, cells) in clusters.iter().enumerate() {
        name(&mut label, cells, id);
    }
    let mut links: Vec<Link> = Vec::new();
    let mut splits: Vec<Option<Vec<Parts>>> = clusters.iter().map(|_| None).collect();
    while tile.rays.len() >= enough as usize {
        let (arrived, reach) = tile.spread(&links, &label, clusters.len());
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
            let lifted = tile.lift(id as u32, &clusters[id], &views, &links, &label, clusters.len());
            if lifted.views.len() as u32 <= most {
                continue;
            }
            let splits = splits[id].get_or_insert_with(|| tile.splits(&clusters[id]));
            let stopped: Vec<u32> = splits.par_iter().map(|parts| lifted.stopped(parts)).collect();
            for (parts, stopped) in splits.iter().zip(stopped) {
                if stopped > most {
                    most = stopped;
                    best = Some((id, parts.clone()));
                }
            }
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

    /// `n` cubed cells, each joined to its neighbours by a random opening or none.
    fn cave(n: usize, random: &mut impl FnMut(u32) -> u32) -> Vec<Vec<CellPortal>> {
        let size = EDGE / n as f32;
        let mut out: Vec<Vec<CellPortal>> = (0..n * n * n).map(|_| Vec::new()).collect();
        for c in 0..out.len() {
            let at = [c % n, c / n % n, c / (n * n)];
            for axis in 0..3 {
                let low = [(axis + 1) % 3, (axis + 2) % 3].map(|a| at[a] as f32 * size);
                let whole = (low, low.map(|l| l + size));
                for (side, wall) in [(0, 0), (1, n - 1)] {
                    if at[axis] == wall {
                        out[c].push(CellPortal { target: None, face: (axis * 2 + side) as u8, plane: side as f32 * EDGE, rect: whole });
                    }
                }
                if at[axis] + 1 < n && random(4) > 0 {
                    let from = low.map(|l| l + random(8) as f32 / 8.0 * size);
                    let rect = (from, std::array::from_fn(|k| (from[k] + (1 + random(8)) as f32 / 8.0 * size).min(whole.1[k])));
                    let (other, plane) = (c + n.pow(axis as u32), (at[axis] + 1) as f32 * size);
                    out[c].push(CellPortal { target: Some(other as u32), face: (axis * 2 + 1) as u8, plane, rect });
                    out[other].push(CellPortal { target: Some(c as u32), face: (axis * 2) as u8, plane, rect });
                }
            }
        }
        out
    }

    #[test]
    fn a_lifted_cluster_stops_the_rays_the_whole_graph_stops() {
        let mut state = 7u32;
        let mut random = move |below: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) % below
        };
        let mut stops = 0;
        for _ in 0..4 {
            let portals = cave(4, &mut random);
            let (rays, _) = sample_rays([0.0; 3], [EDGE; 3], f64::from(EDGE / 4.0));
            let ends = rays.iter().map(|_| [random(64), random(64)]).collect();
            let boxes = vec![([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]); 64];
            let tile = Splitter { portals: &portals, boxes, rays, ends, cost: 0.5 * (EDGE / 16.0).powi(2) };
            // Slabs of 16 cells, so the lifted one has clusters on both sides.
            let mut clusters: Parts = (0..4).map(|slab| (slab * 16..slab * 16 + 16).collect()).collect();
            let mut label: Vec<u32> = (0..64).map(|c| c / 16).collect();
            let links = |clusters: &Parts, label: &[u32]| clusters.iter().flat_map(|cells| tile.links(cells, label)).collect::<Vec<_>>();
            let before = links(&clusters, &label);
            let (arrived, reach) = tile.spread(&before, &label, 4);
            let views: Bits = reach[1].iter().zip(&arrived).map(|(r, a)| r & a).collect();
            let lifted = tile.lift(1, &clusters[1], &views, &before, &label, 4);
            let whole = clusters[1].clone();
            for parts in tile.splits(&whole) {
                clusters.truncate(4);
                for (k, part) in parts.iter().enumerate() {
                    let id = if k == 0 { 1 } else { clusters.len() };
                    if k == 0 { clusters[1] = part.clone() } else { clusters.push(part.clone()) }
                    part.iter().for_each(|&c| label[c as usize] = id as u32);
                }
                let (still, _) = tile.spread(&links(&clusters, &label), &label, clusters.len());
                let gone = views.iter().zip(&still).map(|(v, s)| (v & !s).count_ones()).sum::<u32>();
                assert_eq!(lifted.stopped(&parts), gone);
                stops += gone;
            }
        }
        assert!(stops > 0, "some split has to stop a ray");
    }
}
