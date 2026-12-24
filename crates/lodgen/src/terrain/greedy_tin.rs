//! Greedy-insertion TIN over a height grid (Garland & Heckbert, algorithm III) on a quad-edge
//! Delaunay triangulation, in f32.

const EPS: f32 = 1e-6;
const NO_FACE: u32 = u32::MAX;
const NOT_IN_HEAP: u32 = u32::MAX;

type Point = [f32; 2];

fn rot(e: u32) -> u32 {
    (e & !3) | ((e + 1) & 3)
}

fn sym(e: u32) -> u32 {
    (e & !3) | ((e + 2) & 3)
}

fn inv_rot(e: u32) -> u32 {
    (e & !3) | ((e + 3) & 3)
}

fn area(a: Point, b: Point, c: Point) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn length(v: Point) -> f32 {
    (v[0] * v[0] + v[1] * v[1]).sqrt()
}

fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}

fn in_circle(a: Point, b: Point, c: Point, d: Point) -> bool {
    let norm = |p: Point| p[0] * p[0] + p[1] * p[1];
    (((norm(a) * area(b, c, d)) - (norm(b) * area(a, c, d))) + (norm(c) * area(a, b, d))) - (norm(d) * area(a, b, c)) > EPS
}

struct Face {
    anchor: u32,
    slot: u32,
    candidate: [usize; 2],
}

pub(super) struct Tin<'a> {
    size: usize,
    heights: &'a [f32],
    used: Vec<bool>,
    count: i64,
    next: Vec<u32>,
    /// Origin and left face of each primal directed edge, indexed by `e >> 1`.
    org: Vec<Point>,
    lface: Vec<u32>,
    start: u32,
    /// In creation order; the face list is this read newest first.
    faces: Vec<Face>,
    heap: Vec<(f32, u32)>,
}

impl<'a> Tin<'a> {
    /// The initial two-triangle mesh over a `size` × `size` grid, both faces scanned before the
    /// corners are marked used.
    pub(super) fn new(size: usize, heights: &'a [f32]) -> Self {
        let mut tin = Tin {
            size,
            heights,
            used: vec![false; size * size],
            count: 0,
            next: Vec::new(),
            org: Vec::new(),
            lface: Vec::new(),
            start: 0,
            faces: Vec::new(),
            heap: Vec::new(),
        };
        let max = (size - 1) as f32;
        let (a, b, c, d) = ([0.0, 0.0], [0.0, max], [max, max], [max, 0.0]);
        let ea = tin.make_edge(a, b);
        let eb = tin.make_edge(b, c);
        tin.splice(sym(ea), eb);
        let ec = tin.make_edge(c, d);
        tin.splice(sym(eb), ec);
        let ed = tin.make_edge(d, a);
        tin.splice(sym(ec), ed);
        tin.splice(sym(ed), ea);
        let diagonal = tin.make_edge(a, c);
        tin.splice(sym(ed), diagonal);
        tin.splice(sym(eb), sym(diagonal));
        tin.start = ea;
        let first = tin.make_face(sym(ea));
        tin.scan(first);
        let second = tin.make_face(sym(ec));
        tin.scan(second);
        for [x, y] in [a, b, c, d] {
            tin.used[x as usize + y as usize * size] = true;
        }
        tin.count = 4;
        tin
    }

    /// Forced posts first (no hint face, no limit), then greedy insertion until the worst error is
    /// below `tau` or more than `limit` points are in.
    pub(super) fn run(&mut self, tau: f32, limit: i64, forced: &[[usize; 2]]) {
        for &[x, y] in forced {
            self.select(x, y, None);
        }
        while !(self.max_error() < tau || self.count > limit) {
            let Some(face) = self.extract() else { break };
            let [x, y] = self.faces[face as usize].candidate;
            self.select(x, y, Some(face));
        }
    }

    pub(super) fn max_error(&self) -> f32 {
        self.heap.first().map_or(0.0, |&(key, _)| key)
    }

    #[cfg(test)]
    pub(super) fn point_count(&self) -> i64 {
        self.count
    }

    /// Posts in first-seen order over the face list (newest first), and one triangle per face.
    pub(super) fn output(&self) -> (Vec<[usize; 2]>, Vec<[u32; 3]>) {
        let mut index = vec![u32::MAX; self.size * self.size];
        let mut posts = Vec::new();
        let mut tris = Vec::with_capacity(self.faces.len());
        for face in self.faces.iter().rev() {
            let mut tri = [0u32; 3];
            for (corner, p) in self.face_vertices(face.anchor).into_iter().enumerate() {
                let post = [p[0] as usize, p[1] as usize];
                let i = post[0] + post[1] * self.size;
                if index[i] == u32::MAX {
                    index[i] = posts.len() as u32;
                    posts.push(post);
                }
                tri[corner] = index[i];
            }
            tris.push(tri);
        }
        (posts, tris)
    }

    fn onext(&self, e: u32) -> u32 {
        self.next[e as usize]
    }

    fn oprev(&self, e: u32) -> u32 {
        rot(self.onext(rot(e)))
    }

    fn dprev(&self, e: u32) -> u32 {
        inv_rot(self.onext(inv_rot(e)))
    }

    fn lnext(&self, e: u32) -> u32 {
        rot(self.onext(inv_rot(e)))
    }

    fn lprev(&self, e: u32) -> u32 {
        sym(self.onext(e))
    }

    fn rnext(&self, e: u32) -> u32 {
        inv_rot(self.onext(rot(e)))
    }

    fn rprev(&self, e: u32) -> u32 {
        self.onext(sym(e))
    }

    fn org(&self, e: u32) -> Point {
        self.org[(e >> 1) as usize]
    }

    fn dest(&self, e: u32) -> Point {
        self.org(sym(e))
    }

    fn set_end_points(&mut self, e: u32, org: Point, dest: Point) {
        self.org[(e >> 1) as usize] = org;
        self.org[(sym(e) >> 1) as usize] = dest;
    }

    fn lface(&self, e: u32) -> u32 {
        self.lface[(e >> 1) as usize]
    }

    fn make_edge(&mut self, org: Point, dest: Point) -> u32 {
        let e = self.next.len() as u32;
        self.next.extend([e, e + 3, e + 2, e + 1]);
        self.org.extend([org, dest]);
        self.lface.extend([NO_FACE, NO_FACE]);
        e
    }

    fn splice(&mut self, a: u32, b: u32) {
        let alpha = rot(self.onext(a));
        let beta = rot(self.onext(b));
        let t1 = self.onext(b);
        let t2 = self.onext(a);
        let t3 = self.onext(beta);
        let t4 = self.onext(alpha);
        self.next[a as usize] = t1;
        self.next[b as usize] = t2;
        self.next[alpha as usize] = t3;
        self.next[beta as usize] = t4;
    }

    fn connect(&mut self, a: u32, b: u32) -> u32 {
        let (org, dest) = (self.dest(a), self.org(b));
        let e = self.make_edge(org, dest);
        let a_next = self.lnext(a);
        self.splice(e, a_next);
        self.splice(sym(e), b);
        e
    }

    fn delete_edge(&mut self, e: u32) {
        let prev = self.oprev(e);
        self.splice(e, prev);
        let prev = self.oprev(sym(e));
        self.splice(sym(e), prev);
    }

    fn swap(&mut self, e: u32) {
        let (f1, f2) = (self.lface(e), self.lface(sym(e)));
        let a = self.oprev(e);
        let b = self.oprev(sym(e));
        self.splice(e, a);
        self.splice(sym(e), b);
        let a_next = self.lnext(a);
        self.splice(e, a_next);
        let b_next = self.lnext(b);
        self.splice(sym(e), b_next);
        let (org, dest) = (self.dest(a), self.dest(b));
        self.set_end_points(e, org, dest);
        self.reshape(f1, e);
        self.reshape(f2, sym(e));
    }

    fn left_of(&self, x: Point, e: u32) -> bool {
        area(x, self.org(e), self.dest(e)) > 0.0
    }

    fn right_of(&self, x: Point, e: u32) -> bool {
        area(x, self.dest(e), self.org(e)) > 0.0
    }

    fn on_edge(&self, x: Point, e: u32) -> bool {
        let (o, d) = (self.org(e), self.dest(e));
        let t1 = length(sub(x, o));
        let t2 = length(sub(x, d));
        if t1 < EPS || t2 < EPS {
            return true;
        }
        let t3 = length(sub(o, d));
        if t1 > t3 || t2 > t3 {
            return false;
        }
        let v = sub(d, o);
        let len = length(v);
        let alpha = v[1] / len;
        let beta = (-v[0]) / len;
        let gamma = -((alpha * o[0]) + (beta * o[1]));
        (((alpha * x[0]) + (beta * x[1])) + gamma).abs() < EPS
    }

    fn is_hull_edge(&self, e: u32) -> bool {
        !self.right_of(self.dest(self.oprev(e)), e)
    }

    fn is_interior(&self, e: u32) -> bool {
        self.lnext(self.lnext(self.lnext(e))) == e && self.rnext(self.rnext(self.rnext(e))) == e
    }

    /// Lischinski's walk, always stepping to Onext where it would choose at random.
    fn locate(&mut self, x: Point, start: u32) -> u32 {
        let mut e = start;
        let mut t = area(x, self.dest(e), self.org(e));
        if t > 0.0 {
            t = -t;
            e = sym(e);
        }
        loop {
            let eo = self.onext(e);
            let ed = self.dprev(e);
            let to = area(x, self.dest(eo), self.org(eo));
            let td = area(x, self.dest(ed), self.org(ed));
            if td > 0.0 {
                if to > 0.0 || (to == 0.0 && t == 0.0) {
                    break;
                }
                t = to;
                e = eo;
            } else if to > 0.0 {
                if td == 0.0 && t == 0.0 {
                    break;
                }
                t = td;
                e = ed;
            } else if t == 0.0 && !self.left_of(self.dest(eo), e) {
                e = sym(e);
            } else {
                t = to;
                e = eo;
            }
        }
        self.start = e;
        e
    }

    fn face_vertices(&self, anchor: u32) -> [Point; 3] {
        [self.org(anchor), self.dest(anchor), self.org(self.lprev(anchor))]
    }

    fn reshape(&mut self, face: u32, e: u32) {
        self.faces[face as usize].anchor = e;
        let (next, prev) = (self.lnext(e), self.lprev(e));
        for edge in [e, next, prev] {
            self.lface[(edge >> 1) as usize] = face;
        }
    }

    fn make_face(&mut self, e: u32) -> u32 {
        let face = self.faces.len() as u32;
        self.faces.push(Face { anchor: e, slot: NOT_IN_HEAP, candidate: [0, 0] });
        self.reshape(face, e);
        self.heap_insert(face, -1.0);
        face
    }

    fn scan(&mut self, face: u32) {
        let p = self.face_vertices(self.faces[face as usize].anchor);
        let size = self.size;
        let height = |q: Point| self.heights[q[0] as usize + q[1] as usize * size];
        let (z0, z1, z2) = (height(p[0]), height(p[1]), height(p[2]));
        let u = [p[1][0] - p[0][0], p[1][1] - p[0][1], z1 - z0];
        let v = [p[2][0] - p[0][0], p[2][1] - p[0][1], z2 - z0];
        let den = u[0] * v[1] - u[1] * v[0];
        let a = (u[2] * v[1] - u[1] * v[2]) / den;
        let b = (u[0] * v[2] - u[2] * v[0]) / den;
        let c = (z0 - a * p[0][0]) - b * p[0][1];

        let mut sorted = p;
        sorted.sort_by(|l, r| l[1].total_cmp(&r[1]));
        let [v0, v1, v2] = sorted;
        let s01 = (v1[0] - v0[0]) / (v1[1] - v0[1]);
        let s02 = (v2[0] - v0[0]) / (v2[1] - v0[1]);
        let s12 = (v2[0] - v1[0]) / (v2[1] - v1[1]);

        let mut best = f32::NEG_INFINITY;
        let mut candidate = [0usize; 2];
        let mut scan_row = |y: usize, xa: f32, xb: f32| {
            let (lo, hi) = (xa.min(xb).ceil(), xa.max(xb).floor());
            // min/max skip one NaN operand, so lo is NaN only when hi is too.
            if lo.is_nan() || lo > hi {
                return;
            }
            // Spans stay within the triangle's posts up to f32 drift; the clamp only guards indexing.
            let lo = lo.max(0.0);
            let hi = hi.min((size - 1) as f32);
            let mut z = ((a * lo) + (b * y as f32)) + c;
            for x in lo as usize..=hi as usize {
                let i = x + y * size;
                if !self.used[i] {
                    let error = (self.heights[i] - z).abs();
                    // A NaN error takes the slot and the next post takes it back.
                    if error > best || error.is_nan() || best.is_nan() {
                        best = error;
                        candidate = [x, y];
                    }
                }
                z += a;
            }
        };
        let (y0, y1, y2) = (v0[1] as usize, v1[1] as usize, v2[1] as usize);
        let (mut xa, mut xb) = (v0[0], v0[0]);
        for y in y0..y1 {
            scan_row(y, xa, xb);
            xa += s01;
            xb += s02;
        }
        xa = v1[0];
        for y in y1..=y2 {
            scan_row(y, xa, xb);
            xa += s12;
            xb += s02;
        }

        let slot = self.faces[face as usize].slot;
        if best < 0.0001 {
            if slot != NOT_IN_HEAP {
                self.heap_kill(slot as usize);
            }
            return;
        }
        self.faces[face as usize].candidate = candidate;
        if slot == NOT_IN_HEAP {
            self.heap_insert(face, best);
        } else {
            self.heap_update(slot as usize, best);
        }
    }

    fn select(&mut self, x: usize, y: usize, hint: Option<u32>) {
        let i = x + y * self.size;
        if self.used[i] {
            return;
        }
        self.used[i] = true;
        self.count += 1;
        let p = [x as f32, y as f32];
        let from = hint.map_or(self.start, |face| self.faces[face as usize].anchor);
        let e = self.locate(p, from);
        if let Some(first_spoke) = self.spoke(p, e) {
            self.optimize(p, sym(first_spoke));
        }
    }

    fn spoke(&mut self, x: Point, mut e: u32) -> Option<u32> {
        if x == self.org(e) || x == self.dest(e) {
            return None;
        }
        let mut reused = vec![self.lface(e)];
        let mut boundary = None;
        if self.on_edge(x, e) {
            if self.is_hull_edge(e) {
                boundary = Some(e);
            } else {
                reused.push(self.lface(sym(e)));
                e = self.oprev(e);
                let doomed = self.onext(e);
                self.delete_edge(doomed);
            }
        }
        let first = self.make_edge(self.org(e), x);
        self.splice(first, e);
        self.start = first;
        let mut base = first;
        loop {
            base = self.connect(e, sym(base));
            e = self.oprev(base);
            if self.lnext(e) == first {
                break;
            }
        }
        if let Some(edge) = boundary {
            self.delete_edge(edge);
        }
        let mut base = if boundary.is_some() { self.rprev(first) } else { sym(first) };
        loop {
            match reused.pop() {
                Some(face) => self.reshape(face, base),
                None => {
                    self.make_face(base);
                }
            }
            base = self.onext(base);
            if base == sym(first) {
                break;
            }
        }
        Some(first)
    }

    fn optimize(&mut self, x: Point, start: u32) {
        let mut spoke = start;
        loop {
            let e = self.lnext(spoke);
            if self.is_interior(e) && in_circle(self.org(e), self.dest(self.oprev(e)), self.dest(e), x) {
                self.swap(e);
            } else {
                spoke = self.onext(spoke);
                if spoke == start {
                    break;
                }
            }
        }
        loop {
            let face = self.lface(self.lnext(spoke));
            if face != NO_FACE {
                self.scan(face);
            }
            spoke = self.onext(spoke);
            if spoke == start {
                break;
            }
        }
    }

    fn heap_swap(&mut self, i: usize, j: usize) {
        self.heap.swap(i, j);
        self.faces[self.heap[i].1 as usize].slot = i as u32;
        self.faces[self.heap[j].1 as usize].slot = j as u32;
    }

    fn upheap(&mut self, mut i: usize) {
        while i > 0 {
            let parent = (i - 1) / 2;
            if self.heap[i].0 > self.heap[parent].0 {
                self.heap_swap(i, parent);
                i = parent;
            } else {
                break;
            }
        }
    }

    fn downheap(&mut self, mut i: usize) {
        let n = self.heap.len();
        loop {
            let (left, right) = (2 * i + 1, 2 * i + 2);
            let mut largest = i;
            if left < n && self.heap[left].0 > self.heap[largest].0 {
                largest = left;
            }
            if right < n && self.heap[right].0 > self.heap[largest].0 {
                largest = right;
            }
            if largest == i {
                break;
            }
            self.heap_swap(i, largest);
            i = largest;
        }
    }

    fn heap_insert(&mut self, face: u32, key: f32) {
        self.heap.push((key, face));
        let i = self.heap.len() - 1;
        self.faces[face as usize].slot = i as u32;
        self.upheap(i);
    }

    fn heap_update(&mut self, i: usize, key: f32) {
        let old = self.heap[i].0;
        self.heap[i].0 = key;
        if key < old {
            self.downheap(i);
        } else {
            self.upheap(i);
        }
    }

    fn extract(&mut self) -> Option<u32> {
        let last = self.heap.len().checked_sub(1)?;
        self.heap_swap(0, last);
        let (_, face) = self.heap.pop()?;
        self.faces[face as usize].slot = NOT_IN_HEAP;
        self.downheap(0);
        Some(face)
    }

    fn heap_kill(&mut self, i: usize) {
        let last = self.heap.len() - 1;
        self.heap_swap(i, last);
        let (removed, face) = self.heap.pop().expect("killed slot is in the heap");
        self.faces[face as usize].slot = NOT_IN_HEAP;
        if i < self.heap.len() {
            if self.heap[i].0 < removed {
                self.downheap(i);
            } else {
                self.upheap(i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimate(size: usize, heights: &[f32], tau: f32, limit: i64) -> Tin<'_> {
        let mut tin = Tin::new(size, heights);
        tin.run(tau, limit, &[]);
        tin
    }

    #[test]
    fn initial_rings_and_faces_follow_the_square_cut_by_its_diagonal() {
        let heights = vec![0.0; 81];
        let tin = Tin::new(9, &heights);
        let ring = |from: u32| {
            let mut out = vec![tin.dest(from)];
            let mut e = tin.onext(from);
            while e != from {
                out.push(tin.dest(e));
                e = tin.onext(e);
            }
            out
        };
        let (a, b, c, d) = ([0.0, 0.0], [0.0, 8.0], [8.0, 8.0], [8.0, 0.0]);
        // Starting edge a→b: ring at a counter-clockwise is a→b, a→d, a→c.
        assert_eq!(ring(tin.start), vec![b, d, c]);
        let (posts, tris) = tin.output();
        assert_eq!(posts.len(), 4);
        // Newest face first: d, c, a then b, a, c.
        assert_eq!(posts, vec![[8, 0], [8, 8], [0, 0], [0, 8]]);
        assert_eq!(tris, vec![[0, 1, 2], [3, 2, 1]]);
        assert_eq!(tin.face_vertices(tin.faces[0].anchor), [b, a, c]);
        assert_eq!(tin.face_vertices(tin.faces[1].anchor), [d, c, a]);
    }

    #[test]
    fn a_binding_limit_leaves_one_point_more() {
        let heights: Vec<f32> = (0..17 * 17).map(|i| ((i * 37) % 100) as f32).collect();
        let tin = decimate(17, &heights, 0.01, 10);
        assert!(tin.point_count() <= 11);
        assert_eq!(tin.output().0.len() as i64, tin.point_count());
    }

    #[test]
    fn insertion_stops_below_the_error_threshold() {
        let heights: Vec<f32> = (0..17 * 17)
            .map(|i| {
                let (x, y) = ((i % 17) as f32, (i / 17) as f32);
                40.0 * (0.6 * x).sin() + 30.0 * (0.4 * y).cos()
            })
            .collect();
        let tin = decimate(17, &heights, 5.0, 289);
        assert!(tin.max_error() < 5.0);
        let (posts, tris) = tin.output();
        assert!(posts.len() < 289);
        // A triangulation of a convex grid: 2n − h − 2 triangles for h hull posts.
        let hull = posts.iter().filter(|p| p[0] % 16 == 0 || p[1] % 16 == 0).count();
        assert_eq!(tris.len(), 2 * posts.len() - hull - 2);
    }

    #[test]
    fn forced_border_lattice_triangulates_a_flat_grid() {
        let heights = vec![0.0; 129 * 129];
        let forced: Vec<[usize; 2]> = (0..129)
            .step_by(8)
            .flat_map(|y| (0..129).step_by(8).map(move |x| [x, y]))
            .filter(|&[x, y]| x % 128 == 0 || y % 128 == 0)
            .collect();
        let mut tin = Tin::new(129, &heights);
        tin.run(10.0, 0, &forced);
        let (posts, tris) = tin.output();
        assert_eq!((posts.len(), tris.len()), (64, 62));
    }
}
