//! CK Umbra's cell optimizer, modes 1 (box growth) and 2 (pairing), as read
//! from CK 1.11.240 (dispatcher 0x18bf910;
//! `tools/re/projects/ck_previs_precombine/HOW_PREVIS_WORKS.md` §9). A set of
//! cells merges while a camera on its boundary sees most of the rest of that
//! boundary: `cost = blocked / sampled × boundary area ≤ p²`, sampled with
//! float32 Halton points exactly as CK does.

use std::cell::RefCell;
use std::sync::OnceLock;

use rustc_hash::FxHashMap;

use crate::f32ops::Vec3;

/// An axis-aligned rect on a plane. `face` is `axis * 2 + side` as on portals (the side its cell leaves
/// through). `u` and `v` span axes `(axis + 1) % 3` and `(axis + 2) % 3`, CK's order, which its sampling
/// depends on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub face: u8,
    pub plane: f32,
    pub u: [f32; 2],
    pub v: [f32; 2],
}

/// A cell of one tile: its open rects on the tile's faces (footprints) and
/// its portals to other cells of the tile.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    pub footprints: Vec<Rect>,
    pub portals: Vec<(Rect, u32)>,
}

const BOX_GROWTH_SAMPLES: u32 = 200;
const PAIRING_SAMPLES: u32 = 1000;
const BOX_GROWTH_PASSES: usize = 100;

type Bounds = (Vec3, Vec3);

type End = (u32, Vec3);

impl Rect {
    fn axis(&self) -> usize {
        (self.face >> 1) as usize
    }

    fn area(&self) -> f32 {
        (self.v[1] - self.v[0]) * (self.u[1] - self.u[0])
    }

    fn turned(self) -> Rect {
        Rect { face: self.face ^ 1, ..self }
    }

    fn point(&self, a: f32, b: f32) -> Vec3 {
        let axis = self.axis();
        let mut p = [0.0; 3];
        p[axis] = self.plane;
        p[(axis + 1) % 3] = (self.u[1] - self.u[0]) * a + self.u[0];
        p[(axis + 2) % 3] = (self.v[1] - self.v[0]) * b + self.v[0];
        p
    }

    fn bounds(&self) -> Bounds {
        let axis = self.axis();
        let (mut lo, mut hi) = ([self.plane; 3], [self.plane; 3]);
        (lo[(axis + 1) % 3], hi[(axis + 1) % 3]) = (self.u[0], self.u[1]);
        (lo[(axis + 2) % 3], hi[(axis + 2) % 3]) = (self.v[0], self.v[1]);
        (lo, hi)
    }

    fn faces(&self, p: &Vec3) -> bool {
        let x = p[self.axis()];
        if self.face & 1 == 1 { x > self.plane } else { x < self.plane }
    }

    /// CK's portal crossing test (0x18c5e20, 0x18ba5d0): the line through
    /// `p` and `q`, not the segment, against the closed rect.
    fn crosses(&self, p: &Vec3, q: &Vec3) -> bool {
        let axis = self.axis();
        let (ua, va) = ((axis + 1) % 3, (axis + 2) % 3);
        if p[axis] == self.plane || q[axis] == self.plane {
            return false;
        }
        let code = |x: &Vec3| {
            let u = if self.u[0] > x[ua] { 1 } else if x[ua] > self.u[1] { 4 } else { 0 };
            let v = if self.v[0] > x[va] { 2 } else if x[va] > self.v[1] { 8 } else { 0 };
            u | v
        };
        let (from, to) = (code(p), code(q));
        if from == 0 && to == 0 {
            return true;
        }
        if from & to != 0 {
            return false;
        }
        let d = [q[0] - p[0], q[1] - p[1], q[2] - p[2]];
        if d[axis] == 0.0 {
            return false;
        }
        let t = (self.plane - p[axis]) / d[axis];
        let (mut lo, mut hi) = (t, t);
        for (k, [a, b]) in [(ua, self.u), (va, self.v)] {
            if d[k] != 0.0 {
                let (ta, tb) = ((a - p[k]) / d[k], (b - p[k]) / d[k]);
                lo = lo.max(ta.min(tb));
                hi = hi.min(ta.max(tb));
            }
        }
        hi >= lo
    }
}

/// Radical inverse of `s` in base `b`, accumulated in float32 as CK does.
fn radical(mut s: u32, b: u32) -> f32 {
    let (mut f, mut base) = (0.0f32, b);
    while s > 0 {
        f += (s % b) as f32 / base as f32;
        s /= b;
        base *= b;
    }
    f
}

/// Halton points in bases 2, 3, 5, 7 and 11 for samples 0..=1000.
fn halton() -> &'static [[f32; 5]] {
    static TABLE: OnceLock<Vec<[f32; 5]>> = OnceLock::new();
    TABLE.get_or_init(|| (0..=PAIRING_SAMPLES).map(|s| [2, 3, 5, 7, 11].map(|b| radical(s, b))).collect())
}

/// Picks rects in proportion to their area, reusing the sums across evaluations.
#[derive(Default)]
struct Picker {
    cumulative: Vec<f64>,
}

impl Picker {
    fn fill<'a>(&mut self, rects: impl IntoIterator<Item = &'a Rect>) {
        let mut sum = 0.0;
        self.cumulative.clear();
        self.cumulative.extend(rects.into_iter().map(|r| {
            sum += r.area() as f64;
            sum
        }));
    }

    fn pick(&self, at: f32) -> usize {
        let n = self.cumulative.len();
        let target = at as f64 * self.cumulative[n - 1];
        self.chosen(self.cumulative.partition_point(|&c| c < target), at)
    }

    /// [`Picker::pick`] for an `at` no smaller than the last one passed with
    /// `cursor`. Areas are never negative, so the sums never decrease and
    /// the first one reaching a larger target lies at or after the last.
    fn pick_rising(&self, cursor: &mut usize, at: f32) -> usize {
        let n = self.cumulative.len();
        let target = at as f64 * self.cumulative[n - 1];
        while *cursor < n && self.cumulative[*cursor] < target {
            *cursor += 1;
        }
        self.chosen(*cursor, at)
    }

    fn chosen(&self, index: usize, at: f32) -> usize {
        let n = self.cumulative.len();
        if index < n { index } else { ((n as f64 * at as f64) as usize).min(n - 1) }
    }
}

/// Box growth's samples in rising order of their base 2 Halton point, which
/// picks each one's second rect: taken in this order, one pass over the
/// areas picks them all ([`Picker::pick_rising`]).
fn by_second_pick() -> &'static [u32] {
    static ORDER: OnceLock<Vec<u32>> = OnceLock::new();
    ORDER.get_or_init(|| {
        let mut order: Vec<u32> = (1..=BOX_GROWTH_SAMPLES).collect();
        order.sort_by(|&a, &b| halton()[a as usize][0].total_cmp(&halton()[b as usize][0]));
        order
    })
}

fn sample_point(s: u32, samples: u32) -> (f32, [f32; 5]) {
    (((s - 1) as f32 + 0.5) / samples as f32, halton()[s as usize])
}

fn portal_box(graph: &[Node], cells: impl IntoIterator<Item = u32>) -> Bounds {
    let mut out = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for cell in cells {
        for (rect, _) in &graph[cell as usize].portals {
            let (lo, hi) = rect.bounds();
            for k in 0..3 {
                out.0[k] = out.0[k].min(lo[k]);
                out.1[k] = out.1[k].max(hi[k]);
            }
        }
    }
    out
}

/// Closed overlap on all three axes and positive overlap on at least two.
fn touches(rect: &Rect, bounds: &Bounds) -> bool {
    let (lo, hi) = rect.bounds();
    let (mut closed, mut strict) = (0, 0);
    for k in 0..3 {
        if hi[k] >= bounds.0[k] && bounds.1[k] >= lo[k] {
            closed += 1;
            strict += usize::from(hi[k] > bounds.0[k] && bounds.1[k] > lo[k]);
        }
    }
    closed == 3 && strict >= 2
}

#[derive(Default)]
struct Flood {
    inside: Vec<bool>,
    stack: Vec<u32>,
}

impl Flood {
    #[cfg(test)]
    fn new(cells: usize) -> Self {
        Flood { inside: vec![false; cells], stack: Vec::new() }
    }

    /// The unassigned cells reached from `seed` through portals touching
    /// `bounds` that do not lie on its face on their side, unless their face
    /// is `open` (0x18b64f0), into `out`.
    fn run(&mut self, graph: &[Node], seed: u32, open: Option<u8>, bounds: &Bounds, assigned: &[bool], out: &mut Vec<u32>) {
        out.clear();
        self.inside[seed as usize] = true;
        out.push(seed);
        self.stack.push(seed);
        while let Some(cell) = self.stack.pop() {
            for &(rect, target) in &graph[cell as usize].portals {
                if assigned[target as usize] || self.inside[target as usize] || !touches(&rect, bounds) {
                    continue;
                }
                let edge = if rect.face & 1 == 0 { bounds.0[rect.axis()] } else { bounds.1[rect.axis()] };
                if open == Some(rect.face) || edge != rect.plane {
                    self.inside[target as usize] = true;
                    out.push(target);
                    self.stack.push(target);
                }
            }
        }
        for &cell in out.iter() {
            self.inside[cell as usize] = false;
        }
    }
}

/// Line walks through one set's cells, over the portals between them,
/// gathered on the set's first walk and indexed by the cells' order in it.
#[derive(Default)]
struct Walk {
    local: Vec<u32>,
    start: Vec<u32>,
    portals: Vec<(Rect, u32)>,
    built: bool,
    seen: Vec<bool>,
    /// The search's path: the portals each cell on it has left to try, as a
    /// range of `portals`.
    stack: Vec<(u32, u32)>,
}

impl Walk {
    #[cfg(test)]
    fn new(cells: usize) -> Self {
        Walk { local: vec![u32::MAX; cells], start: Vec::new(), portals: Vec::new(), built: false, seen: Vec::new(), stack: Vec::new() }
    }

    fn finish(&mut self, cells: &[u32]) {
        if self.built {
            for &cell in cells {
                self.local[cell as usize] = u32::MAX;
            }
            self.built = false;
        }
    }

    fn build(&mut self, graph: &[Node], cells: &[u32]) {
        for (i, &cell) in cells.iter().enumerate() {
            self.local[cell as usize] = i as u32;
        }
        self.start.clear();
        self.portals.clear();
        for &cell in cells {
            self.start.push(self.portals.len() as u32);
            for &(rect, target) in &graph[cell as usize].portals {
                let t = self.local[target as usize];
                if t != u32::MAX {
                    self.portals.push((rect, t));
                }
            }
        }
        self.start.push(self.portals.len() as u32);
        self.seen.clear();
        self.seen.resize(cells.len(), false);
        self.built = true;
    }

    /// Whether the line `p`–`q` gets from cell `from` to cell `to` of set
    /// `cells` through portals between its cells.
    fn visible(&mut self, graph: &[Node], cells: &[u32], (from, p): End, (to, q): End) -> bool {
        if from == to {
            return true;
        }
        if !self.built {
            self.build(graph, cells);
        }
        let (from, to) = (self.local[from as usize], self.local[to as usize]);
        // Reachability does not depend on the search order: each cell reached
        // tries its portals straight into `to` first, which is where most
        // lines go, and the search leaves those portals out.
        if self.enters(from, to, &p, &q) {
            return true;
        }
        self.seen.fill(false);
        self.seen[from as usize] = true;
        self.seen[to as usize] = true;
        self.stack.clear();
        self.stack.push((self.start[from as usize], self.start[from as usize + 1]));
        while let Some((next, end)) = self.stack.last_mut() {
            if next == end {
                self.stack.pop();
                continue;
            }
            let (rect, target) = self.portals[*next as usize];
            *next += 1;
            if self.seen[target as usize] || !rect.crosses(&p, &q) {
                continue;
            }
            if self.enters(target, to, &p, &q) {
                return true;
            }
            self.seen[target as usize] = true;
            self.stack.push((self.start[target as usize], self.start[target as usize + 1]));
        }
        false
    }

    fn enters(&self, cell: u32, to: u32, p: &Vec3, q: &Vec3) -> bool {
        let range = self.start[cell as usize] as usize..self.start[cell as usize + 1] as usize;
        self.portals[range].iter().any(|(rect, target)| *target == to && rect.crosses(p, q))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Draw {
    Skipped,
    Blocked,
    Seen,
}

/// Whether a cost sampled by `samples` draws passes `fits(blocked, counted)`, drawing only until the draws left
/// cannot change the answer. The cost never falls with more blocked draws or fewer counted ones (float
/// rounding is monotone), so with `left` draws to go it is at least that of the blocked draws over every draw
/// counting, and at most that of every draw left blocked over the draws counted so far. With none counted it
/// fits, so neither bound holds before a draw counts.
fn sampled_fits(samples: u32, fits: impl Fn(u32, u32) -> bool, mut draw: impl FnMut(u32) -> Draw) -> bool {
    let (mut blocked, mut counted) = (0u32, 0u32);
    for s in 1..=samples {
        let left = samples - s + 1;
        if counted > 0 && !fits(blocked, counted + left) {
            return false;
        }
        if counted > 0 && fits(blocked + left, counted) {
            return true;
        }
        match draw(s) {
            Draw::Skipped => {}
            Draw::Blocked => (blocked, counted) = (blocked + 1, counted + 1),
            Draw::Seen => counted += 1,
        }
    }
    counted == 0 || fits(blocked, counted)
}

#[derive(Default)]
struct SetScratch {
    inside: Vec<bool>,
    faces: Vec<(Rect, u32)>,
    picker: Picker,
    lines: Vec<(End, End)>,
}

impl SetScratch {
    #[cfg(test)]
    fn new(cells: usize) -> Self {
        SetScratch { inside: vec![false; cells], faces: Vec::new(), picker: Picker::default(), lines: Vec::new() }
    }
}

/// Whether mode 1's cost of `cells` (0x18b9f30) is at most `limit`: sampled
/// over its footprints and its portals out, turned to face into it.
fn set_fits(graph: &[Node], cells: &[u32], walk: &mut Walk, scratch: &mut SetScratch, limit: f32) -> bool {
    let SetScratch { inside, faces, picker, lines } = scratch;
    for &cell in cells {
        inside[cell as usize] = true;
    }
    faces.clear();
    for &cell in cells {
        let node = &graph[cell as usize];
        faces.extend(node.footprints.iter().map(|r| (r.turned(), cell)));
        faces.extend(node.portals.iter().filter(|(_, t)| !inside[*t as usize]).map(|(r, _)| (r.turned(), cell)));
    }
    let fit = faces.is_empty() || sampled_set_fits(graph, cells, faces, picker, lines, walk, limit);
    for &cell in cells {
        inside[cell as usize] = false;
    }
    walk.finish(cells);
    fit
}

/// [`set_fits`] for set `cells` with boundary `faces`.
///
/// The answer is `fits(blocked, counted)` over all the draws, in any order. Every draw's ends come first: they
/// alone say which draws count, which are blocked without a walk and which need one (into `lines`). The walks
/// then run only until those left cannot change the answer ([`sampled_fits`]).
fn sampled_set_fits(
    graph: &[Node],
    cells: &[u32],
    faces: &[(Rect, u32)],
    picker: &mut Picker,
    lines: &mut Vec<(End, End)>,
    walk: &mut Walk,
    limit: f32,
) -> bool {
    let total = faces.iter().fold(0.0f32, |sum, (r, _)| sum + r.area());
    // No more draws are blocked than count, so the cost is at most `total`.
    if (0.0..=limit).contains(&total) {
        return true;
    }
    picker.fill(faces.iter().map(|(r, _)| r));
    let fits = |blocked: u32, samples: u32| blocked as f32 / samples as f32 * total <= limit;
    // Each draw's second rect, picked in rising order of its point.
    let mut seconds = [0u32; BOX_GROWTH_SAMPLES as usize + 1];
    let (halton, mut cursor) = (halton(), 0);
    for &s in by_second_pick() {
        seconds[s as usize] = picker.pick_rising(&mut cursor, halton[s as usize][0]) as u32;
    }
    let (mut cursor, mut blocked, mut counted) = (0, 0u32, 0u32);
    lines.clear();
    for s in 1..=BOX_GROWTH_SAMPLES {
        let (at, [_, h3, h5, h7, h11]) = sample_point(s, BOX_GROWTH_SAMPLES);
        let (i, j) = (picker.pick_rising(&mut cursor, at), seconds[s as usize] as usize);
        let ((first, from), (second, to)) = (faces[i], faces[j]);
        if i == j || (first.face == second.face && first.plane == second.plane) {
            continue;
        }
        counted += 1;
        let (p, q) = (first.point(h3, h5), second.point(h7, h11));
        if !(first.faces(&q) && second.faces(&p)) {
            blocked += 1;
        } else if from != to {
            lines.push(((from, p), (to, q)));
        }
    }
    if counted == 0 {
        return true;
    }
    let mut left = lines.len() as u32;
    for &(from, to) in lines.iter() {
        if !fits(blocked, counted) {
            return false;
        }
        if fits(blocked + left, counted) {
            return true;
        }
        blocked += u32::from(!walk.visible(graph, cells, from, to));
        left -= 1;
    }
    fits(blocked, counted)
}

#[derive(Default)]
struct PairScratch {
    from: Vec<Rect>,
    to: Vec<Rect>,
    between: Vec<Rect>,
    pick_from: Picker,
    pick_to: Picker,
}

/// Whether mode 2's cost of joining cells `a` and `b` (0x18ba5d0) is under
/// `limit`: lines from either one's boundary to the other's that miss every
/// portal between them.
fn pair_fits(graph: &[Node], a: u32, b: u32, scratch: &mut PairScratch, limit: f32) -> bool {
    let PairScratch { from, to, between, pick_from, pick_to } = scratch;
    from.clear();
    to.clear();
    between.clear();
    let (na, nb) = (&graph[a as usize], &graph[b as usize]);
    from.extend(na.footprints.iter().map(|r| r.turned()));
    for &(rect, target) in &na.portals {
        if target == b { between.push(rect) } else { from.push(rect.turned()) }
    }
    to.extend(nb.footprints.iter().map(|r| r.turned()));
    to.extend(nb.portals.iter().filter(|(_, t)| *t != a).map(|(r, _)| r.turned()));
    if from.is_empty() || to.is_empty() {
        return true;
    }
    pick_from.fill(from.iter());
    pick_to.fill(to.iter());
    let total = from.iter().chain(to.iter()).fold(0.0f32, |sum, r| sum + r.area());
    let fits = |blocked: u32, samples: u32| blocked as f32 * total / (samples as f32) < limit;
    let mut cursor = 0;
    sampled_fits(PAIRING_SAMPLES, fits, |s| {
        let (at, [h2, h3, h5, h7, h11]) = sample_point(s, PAIRING_SAMPLES);
        let (first, second) = (from[pick_from.pick_rising(&mut cursor, at)], to[pick_to.pick(h2)]);
        if first.face == second.face && first.plane == second.plane {
            return Draw::Skipped;
        }
        let (p, q) = (first.point(h3, h5), second.point(h7, h11));
        if between.iter().any(|r| r.crosses(&p, &q)) { Draw::Seen } else { Draw::Blocked }
    })
}

#[derive(Default)]
struct BoxScratch {
    assigned: Vec<bool>,
    current: Vec<bool>,
    members: Vec<u32>,
    grown: Vec<u32>,
    walk: Walk,
    flood: Flood,
    cost: SetScratch,
    fits: FxHashMap<u128, bool>,
}

/// Mode 1 (0x18bc000): each unassigned cell in order grows a box of cells
/// one face at a time while the grown set's cost stays at most `p²`.
/// Returns each cell's group and the group count.
fn box_growth(graph: &[Node], p: f32, scratch: &mut BoxScratch) -> (Vec<u32>, u32) {
    let n = graph.len();
    let (mut group, mut groups) = (vec![0; n], 0);
    let BoxScratch { assigned, current, members, grown, walk, flood, cost, fits } = scratch;
    for flags in [&mut *assigned, &mut *current, &mut flood.inside, &mut cost.inside] {
        flags.clear();
        flags.resize(n, false);
    }
    walk.local.clear();
    walk.local.resize(n, u32::MAX);
    walk.built = false;
    flood.stack.clear();
    // A set's cost depends on the set alone, and late passes flood the same sets again.
    fits.clear();
    let mut large_fits: FxHashMap<Vec<u32>, bool> = FxHashMap::default();
    let mut remaining = n;
    for seed in 0..n as u32 {
        if assigned[seed as usize] {
            continue;
        }
        let mut bounds = portal_box(graph, [seed]);
        flood.run(graph, seed, None, &bounds, assigned, grown);
        for &cell in grown.iter() {
            current[cell as usize] = true;
        }
        members.clone_from(grown);
        members.sort_unstable();
        let mut boxed = None;
        'growth: for _ in 0..BOX_GROWTH_PASSES {
            let before = members.len();
            for face in 0..6 {
                if members.len() == remaining {
                    break 'growth;
                }
                flood.run(graph, seed, Some(face), &bounds, assigned, grown);
                // A fit would add no cell and box the same members again:
                // the cost decides nothing, so it is not worked out.
                if grown.iter().all(|&cell| current[cell as usize])
                    && *boxed.get_or_insert_with(|| portal_box(graph, members.iter().copied()) == bounds)
                {
                    continue;
                }
                let fit = if n <= u128::BITS as usize {
                    let key = grown.iter().fold(0, |bits, &cell| bits | (1u128 << cell));
                    *fits.entry(key).or_insert_with(|| {
                        // Face order determines the sampled lines.
                        grown.sort_unstable();
                        set_fits(graph, grown, walk, cost, p * p)
                    })
                } else {
                    grown.sort_unstable();
                    if let Some(&fit) = large_fits.get(grown.as_slice()) {
                        fit
                    } else {
                        let fit = set_fits(graph, grown, walk, cost, p * p);
                        large_fits.insert(grown.clone(), fit);
                        fit
                    }
                };
                if fit {
                    // CK boxes the set as it was before this step.
                    bounds = portal_box(graph, members.iter().copied());
                    let kept = members.len();
                    for &cell in grown.iter() {
                        if !std::mem::replace(&mut current[cell as usize], true) {
                            members.push(cell);
                        }
                    }
                    if members.len() == remaining {
                        break 'growth;
                    }
                    boxed = (members.len() == kept).then_some(true);
                    if boxed.is_none() {
                        members.sort_unstable();
                    }
                }
            }
            if members.len() == before {
                break;
            }
        }
        if members.len() == n {
            return (group, 1);
        }
        remaining -= members.len();
        for &cell in members.iter() {
            group[cell as usize] = groups;
            assigned[cell as usize] = true;
            current[cell as usize] = false;
        }
        groups += 1;
    }
    (group, groups)
}

#[derive(Default)]
struct PairingScratch {
    assigned: Vec<bool>,
    group: Vec<u32>,
    tried: Vec<u32>,
    cost: PairScratch,
}

/// Mode 2: each unassigned cell in order joins the first unassigned cell
/// behind one of its portals (only those on `seam`, `(axis, plane)`, when
/// given) whose pair cost is under `p²`. Pairs only.
fn pairing(graph: &[Node], p: f32, seam: Option<(usize, f32)>, scratch: &mut PairingScratch) -> u32 {
    let n = graph.len();
    let mut groups = 0;
    let PairingScratch { assigned, group, tried, cost } = scratch;
    assigned.clear();
    assigned.resize(n, false);
    group.resize(n, 0);
    for a in 0..n {
        if assigned[a] {
            continue;
        }
        group[a] = groups;
        assigned[a] = true;
        tried.clear();
        for &(rect, target) in &graph[a].portals {
            let on_seam = seam.is_none_or(|(axis, plane)| rect.axis() == axis && rect.plane == plane);
            if assigned[target as usize] || !on_seam || tried.contains(&target) {
                continue;
            }
            tried.push(target);
            if pair_fits(graph, a as u32, target, cost, p * p) {
                group[target as usize] = groups;
                assigned[target as usize] = true;
                break;
            }
        }
        groups += 1;
    }
    groups
}

fn grouped(graph: Vec<Node>, group: &[u32], count: u32) -> Vec<Node> {
    if graph.len() == count as usize {
        return graph;
    }
    let mut out = vec![Node::default(); count as usize];
    for (cell, node) in graph.into_iter().enumerate() {
        let into = &mut out[group[cell] as usize];
        if into.footprints.is_empty() {
            into.footprints = node.footprints;
        } else {
            into.footprints.extend(node.footprints);
        }
        if count > 1 {
            into.portals.extend(node.portals.into_iter().filter_map(|(r, t)| {
                let target = group[t as usize];
                (target != group[cell]).then_some((r, target))
            }));
        }
    }
    out
}

#[derive(Default)]
struct TileScratch {
    growth: BoxScratch,
    pairing: PairingScratch,
}

thread_local! {
    static TILE_SCRATCH: RefCell<TileScratch> = RefCell::default();
}

/// What `ComputeTile` does to one input tile's cells (0x1854200): mode 1,
/// then mode 2, both at `p`. Returns each cell's new label, the label count
/// and the merged graph.
pub fn optimize_tile(graph: Vec<Node>, p: f32) -> (Vec<u32>, u32, Vec<Node>) {
    if graph.len() <= 1 || graph.iter().all(|node| node.portals.is_empty()) {
        return ((0..graph.len() as u32).collect(), graph.len() as u32, graph);
    }
    if graph.len() > u128::BITS as usize {
        return optimize_with_scratch(graph, p, &mut TileScratch::default());
    }
    TILE_SCRATCH.with_borrow_mut(|scratch| {
        let result = optimize_with_scratch(graph, p, scratch);
        let cost = &scratch.pairing.cost;
        if [
            scratch.growth.fits.capacity(),
            scratch.growth.walk.portals.capacity(),
            scratch.growth.cost.faces.capacity(),
            scratch.growth.cost.picker.cumulative.capacity(),
            cost.from.capacity(),
            cost.to.capacity(),
            cost.between.capacity(),
            cost.pick_from.cumulative.capacity(),
            cost.pick_to.cumulative.capacity(),
        ].into_iter().max().unwrap() > 4096 {
            *scratch = TileScratch::default();
        }
        result
    })
}

fn optimize_with_scratch(graph: Vec<Node>, p: f32, scratch: &mut TileScratch) -> (Vec<u32>, u32, Vec<Node>) {
    let (mut labels, count) = box_growth(&graph, p, &mut scratch.growth);
    let grown = grouped(graph, &labels, count);
    if count <= 1 {
        return (labels, count, grown);
    }
    let count = pairing(&grown, p, None, &mut scratch.pairing);
    let second = &scratch.pairing.group;
    if grown.len() != count as usize {
        labels.iter_mut().for_each(|g| *g = second[*g as usize]);
    }
    (labels, count, grouped(grown, second, count))
}

/// The collapse's merge of two tiles on a seam (0x1879cb0): mode 2 at `p`
/// over the portals on the seam plane.
pub fn merge_seam(graph: Vec<Node>, p: f32, axis: usize, plane: f32) -> (Vec<u32>, u32, Vec<Node>) {
    let mut scratch = PairingScratch::default();
    let count = pairing(&graph, p, Some((axis, plane)), &mut scratch);
    let labels = scratch.group;
    let merged = grouped(graph, &labels, count);
    (labels, count, merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(face: u8, plane: f32, u: [f32; 2], v: [f32; 2]) -> Rect {
        Rect { face, plane, u, v }
    }

    /// Cells of `n` × 1 × 1 boxes of edge `edge` along x, open on every tile
    /// face, with a portal of `hole` × `hole` (at the corner) between
    /// neighbours.
    fn row(n: usize, edge: f32, hole: f32) -> Vec<Node> {
        (0..n)
            .map(|i| {
                let (x0, x1) = (i as f32 * edge, (i + 1) as f32 * edge);
                let mut footprints = vec![
                    rect(2, 0.0, [0.0, edge], [x0, x1]),
                    rect(3, edge, [0.0, edge], [x0, x1]),
                    rect(4, 0.0, [x0, x1], [0.0, edge]),
                    rect(5, edge, [x0, x1], [0.0, edge]),
                ];
                let mut portals = Vec::new();
                if i == 0 {
                    footprints.push(rect(0, 0.0, [0.0, edge], [0.0, edge]));
                } else {
                    portals.push((rect(0, x0, [0.0, hole], [0.0, hole]), i as u32 - 1));
                }
                if i == n - 1 {
                    footprints.push(rect(1, x1, [0.0, edge], [0.0, edge]));
                } else {
                    portals.push((rect(1, x1, [0.0, hole], [0.0, hole]), i as u32 + 1));
                }
                Node { footprints, portals }
            })
            .collect()
    }

    #[test]
    fn stopping_early_gives_the_full_count_answer() {
        let draws = [Draw::Skipped, Draw::Blocked, Draw::Seen];
        for samples in 0..7u32 {
            for code in 0..3u32.pow(samples) {
                let draw = |s: u32| draws[(code / 3u32.pow(s - 1) % 3) as usize];
                let blocked = (1..=samples).filter(|&s| draw(s) == Draw::Blocked).count() as u32;
                let counted = (1..=samples).filter(|&s| draw(s) != Draw::Skipped).count() as u32;
                for (total, limit) in [(1000.0f32, 0.0f32), (1000.0, 333.3), (1000.0, 500.0), (900.0, 300.0), (77.7, 25.9), (1000.0, 1000.0)] {
                    for fits in [
                        &(|b: u32, n: u32| b as f32 / n as f32 * total <= limit) as &dyn Fn(u32, u32) -> bool,
                        &|b: u32, n: u32| (b as f32 * total / n as f32) < limit,
                    ] {
                        let full = counted == 0 || fits(blocked, counted);
                        assert_eq!(sampled_fits(samples, fits, draw), full, "{samples} draws, code {code}, {total} {limit}");
                    }
                }
            }
        }
    }

    #[test]
    fn rising_picks_match_searched_picks() {
        let rects: Vec<Rect> = [0.0, 4.0, 0.0, 0.0, 9.0, 1.0, 0.0].iter().map(|&area| rect(0, 0.0, [0.0, 1.0], [0.0, area])).collect();
        let mut picker = Picker::default();
        picker.fill(&rects);
        let mut ats: Vec<f32> = (1..=PAIRING_SAMPLES).map(|s| sample_point(s, PAIRING_SAMPLES).0).collect();
        ats.extend([0.0, 4.0 / 14.0, 13.0 / 14.0, 1.0]);
        ats.sort_by(f32::total_cmp);
        let mut cursor = 0;
        for at in ats {
            assert_eq!(picker.pick_rising(&mut cursor, at), picker.pick(at), "at {at}");
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) % n as u64) as usize
        }

        fn span(&mut self, block: usize) -> [f32; 2] {
            let lo = self.below(7);
            let hi = lo + 1 + self.below(8 - lo);
            [(block * 128 + lo * 16) as f32, (block * 128 + hi * 16) as f32]
        }
    }

    /// A `dims` box of block cells. Most neighbours share a hole and most
    /// cells on a tile face are open on it, each through a rect of its own.
    fn maze(rng: &mut Rng, dims: [usize; 3]) -> Vec<Node> {
        let index = |c: [usize; 3]| (c[2] * dims[1] + c[1]) * dims[0] + c[0];
        let mut graph = vec![Node::default(); dims.iter().product()];
        for cell in (0..graph.len()).map(|i| [i % dims[0], i / dims[0] % dims[1], i / (dims[0] * dims[1])]) {
            for (axis, side) in (0..3).flat_map(|axis| [(axis, 0), (axis, 1)]) {
                let (u, v) = (rng.span(cell[(axis + 1) % 3]), rng.span(cell[(axis + 2) % 3]));
                let r = rect((axis * 2 + side) as u8, ((cell[axis] + side) * 128) as f32, u, v);
                let mut next = cell;
                next[axis] += 1;
                if cell[axis] + side == 0 || cell[axis] + side == dims[axis] {
                    if rng.below(4) > 0 {
                        graph[index(cell)].footprints.push(r);
                    }
                } else if side == 1 && rng.below(5) > 0 {
                    graph[index(cell)].portals.push((r, index(next) as u32));
                    graph[index(next)].portals.push((r.turned(), index(cell) as u32));
                }
            }
        }
        graph
    }

    /// Reference for [`set_fits`]'s draws: none left out, each one's rects searched for and its line walked through
    /// the graph. Also the boundary's area.
    fn first_port_draws(graph: &[Node], cells: &[u32]) -> (Vec<Draw>, f32) {
        let mut faces = Vec::new();
        for &cell in cells {
            let node = &graph[cell as usize];
            faces.extend(node.footprints.iter().map(|r| (r.turned(), cell)));
            faces.extend(node.portals.iter().filter(|(_, t)| !cells.contains(t)).map(|(r, _)| (r.turned(), cell)));
        }
        if faces.is_empty() {
            return (Vec::new(), 0.0);
        }
        let mut picker = Picker::default();
        picker.fill(faces.iter().map(|(r, _)| r));
        let visible = |from: u32, to: u32, p: Vec3, q: Vec3| {
            let (mut seen, mut stack) = (vec![from], vec![from]);
            while let Some(cell) = stack.pop() {
                if cell == to {
                    return true;
                }
                for (rect, target) in &graph[cell as usize].portals {
                    if cells.contains(target) && !seen.contains(target) && rect.crosses(&p, &q) {
                        seen.push(*target);
                        stack.push(*target);
                    }
                }
            }
            false
        };
        let draws = (1..=BOX_GROWTH_SAMPLES).map(|s| {
            let (at, [h2, h3, h5, h7, h11]) = sample_point(s, BOX_GROWTH_SAMPLES);
            let (i, j) = (picker.pick(at), picker.pick(h2));
            let ((first, from), (second, to)) = (faces[i], faces[j]);
            if i == j || (first.face == second.face && first.plane == second.plane) {
                return Draw::Skipped;
            }
            let (p, q) = (first.point(h3, h5), second.point(h7, h11));
            if first.faces(&q) && second.faces(&p) && visible(from, to, p, q) { Draw::Seen } else { Draw::Blocked }
        });
        (draws.collect(), faces.iter().fold(0.0f32, |sum, (r, _)| sum + r.area()))
    }

    /// Reference for [`set_fits`]: the draws in order until those left cannot change the answer.
    fn first_port_set_fits(graph: &[Node], cells: &[u32], limit: f32) -> bool {
        let (draws, total) = first_port_draws(graph, cells);
        let fits = |blocked: u32, samples: u32| blocked as f32 / samples as f32 * total <= limit;
        sampled_fits(draws.len() as u32, fits, |s| draws[s as usize - 1])
    }

    /// Reference for [`box_growth`]: every flooded set's cost worked out.
    fn first_port_box_growth(graph: &[Node], p: f32) -> (Vec<u32>, u32) {
        let n = graph.len();
        let (mut group, mut assigned, mut groups) = (vec![0; n], vec![false; n], 0);
        let (mut flood, mut grown) = (Flood::new(n), Vec::new());
        for seed in 0..n as u32 {
            if assigned[seed as usize] {
                continue;
            }
            let mut bounds = portal_box(graph, [seed]);
            flood.run(graph, seed, None, &bounds, &assigned, &mut grown);
            grown.sort_unstable();
            let mut members = grown.clone();
            for _ in 0..BOX_GROWTH_PASSES {
                let before = members.len();
                for face in 0..6 {
                    flood.run(graph, seed, Some(face), &bounds, &assigned, &mut grown);
                    grown.sort_unstable();
                    if first_port_set_fits(graph, &grown, p * p) {
                        bounds = portal_box(graph, members.iter().copied());
                        members.extend_from_slice(&grown);
                        members.sort_unstable();
                        members.dedup();
                    }
                }
                if members.len() == before {
                    break;
                }
            }
            for &cell in &members {
                group[cell as usize] = groups;
                assigned[cell as usize] = true;
            }
            groups += 1;
        }
        (group, groups)
    }

    #[test]
    fn set_costs_and_box_growth_match_the_first_port() {
        let mut rng = Rng(76);
        let (mut fit, mut unfit, mut merged) = (0, 0, 0);
        for round in 0..60 {
            let dims = [[4, 1, 1], [3, 2, 1], [2, 2, 2], [3, 3, 1], [3, 2, 2], [4, 2, 1]][round % 6];
            let graph = maze(&mut rng, dims);
            let n = graph.len();
            for p in [48.0, 128.0, 224.0] {
                let grown = box_growth(&graph, p, &mut BoxScratch::default());
                assert_eq!(grown, first_port_box_growth(&graph, p), "round {round}, p {p}");
                merged += n - grown.1 as usize;
            }
            let (mut walk, mut scratch) = (Walk::new(n), SetScratch::new(n));
            for _ in 0..12 {
                let mut cells = vec![rng.below(n) as u32];
                for _ in 0..rng.below(2 * n) {
                    let portals = &graph[cells[rng.below(cells.len())] as usize].portals;
                    if !portals.is_empty() {
                        cells.push(portals[rng.below(portals.len())].1);
                    }
                }
                cells.sort_unstable();
                cells.dedup();
                let (draws, total) = first_port_draws(&graph, &cells);
                let blocked = draws.iter().filter(|&&d| d == Draw::Blocked).count() as f32;
                let counted = draws.iter().filter(|&&d| d != Draw::Skipped).count().max(1) as f32;
                let cost = blocked / counted * total;
                for limit in [cost.next_down(), cost, cost.next_up(), 0.0, total.next_down(), total, total * 0.25, 128.0 * 128.0] {
                    let first = first_port_set_fits(&graph, &cells, limit);
                    assert_eq!(set_fits(&graph, &cells, &mut walk, &mut scratch, limit), first, "round {round}, {cells:?}, limit {limit}");
                    *if first { &mut fit } else { &mut unfit } += 1;
                }
            }
        }
        assert!(fit > 500 && unfit > 500 && merged > 100, "{fit} fit, {unfit} unfit, {merged} merged");
    }

    #[test]
    fn a_seam_merge_pairs_only_across_the_seam() {
        let graph = row(4, 128.0, 128.0);
        let (labels, count, merged) = merge_seam(graph.clone(), 64.0, 0, 256.0);
        let joined = &merged[1];
        let footprints: Vec<_> = graph[1].footprints.iter().chain(&graph[2].footprints).copied().collect();
        assert_eq!(joined.footprints, footprints);
        assert_eq!(joined.portals, [(graph[1].portals[0].0, 0), (graph[2].portals[1].0, 2)]);
        assert_eq!((labels, count), (vec![0, 1, 1, 2], 3));
    }

    #[test]
    fn tile_optimization_matches_reference_across_scratch_sizes() {
        let mut rng = Rng(76);
        for dims in [[0, 1, 1], [3, 3, 4], [1, 1, 1], [2, 1, 1], [2, 3, 4], [0, 1, 1], [1, 1, 1], [4, 4, 4], [3, 1, 1], [0, 1, 1], [4, 4, 8], [43, 3, 1], [2, 2, 3], [1, 1, 1]] {
            let n = dims.iter().product();
            for mut graph in [row(n, 128.0, 16.0), maze(&mut rng, dims)] {
                for disconnected in [false, true] {
                    if disconnected {
                        graph.iter_mut().for_each(|node| node.portals.clear());
                    }
                    for p in [0.0, 48.0, 128.0, 224.0] {
                        let (mut labels, count) = first_port_box_growth(&graph, p);
                        let grown = grouped(graph.clone(), &labels, count);
                        let mut scratch = PairingScratch::default();
                        let count = pairing(&grown, p, None, &mut scratch);
                        let second = &scratch.group;
                        labels.iter_mut().for_each(|g| *g = second[*g as usize]);
                        let expected = (labels, count, grouped(grown, second, count));
                        assert_eq!(optimize_tile(graph.clone(), p), expected, "{n} nodes, disconnected {disconnected}, p {p}");
                    }
                }
            }
        }
    }
}
