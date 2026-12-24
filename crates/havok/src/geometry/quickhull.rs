//! 3D quickhull ported from scirs2-spatial 0.4.4 (`convex_hull/algorithms/quickhull.rs`) so havok
//! doesn't pull scirs2 onto the build's critical path. The float operations, thresholds and face
//! order are kept as they are there: the output matches `ConvexHull::new(..).simplices()` exactly
//! (see the parity test), except for coplanar input.
//!
//! Delta: scirs2 returns only the triangle of its three seed points for coplanar input; this port
//! returns the whole flat hull polygon as a triangle fan.
//!
//! Delta: scirs2 never tests a new apex against faces it already finished, which on dense input
//! leaves an open horizon and never terminates; this port tests every live face.

use std::collections::HashSet;

const EPS: f64 = 1e-10;

/// Outward-wound hull triangles, indexing `points`. Needs at least 4 points; empty for collinear input.
pub(crate) fn quickhull_3d(points: &[[f64; 3]]) -> Vec<[usize; 3]> {
    let npoints = points.len();
    let mut extremes = [0usize; 6];
    for i in 1..npoints {
        if points[i][0] < points[extremes[0]][0] {
            extremes[0] = i;
        }
        if points[i][0] > points[extremes[1]][0] {
            extremes[1] = i;
        }
        if points[i][1] < points[extremes[2]][1] {
            extremes[2] = i;
        }
        if points[i][1] > points[extremes[3]][1] {
            extremes[3] = i;
        }
        if points[i][2] < points[extremes[4]][2] {
            extremes[4] = i;
        }
        if points[i][2] > points[extremes[5]][2] {
            extremes[5] = i;
        }
    }

    let mut max_dist = 0.0;
    let mut p1 = 0;
    let mut p2 = 1;
    for i in 0..6 {
        for j in (i + 1)..6 {
            let dist = distance_squared(points[extremes[i]], points[extremes[j]]);
            if dist > max_dist {
                max_dist = dist;
                p1 = extremes[i];
                p2 = extremes[j];
            }
        }
    }

    let mut max_dist = 0.0;
    let mut p3 = 0;
    for i in 0..npoints {
        if i == p1 || i == p2 {
            continue;
        }
        let dist = point_to_line_distance(points[i], points[p1], points[p2]);
        if dist > max_dist {
            max_dist = dist;
            p3 = i;
        }
    }
    if max_dist < EPS {
        return Vec::new();
    }

    let mut max_dist = 0.0;
    let mut p4 = 0;
    for i in 0..npoints {
        if i == p1 || i == p2 || i == p3 {
            continue;
        }
        let dist = point_to_plane_distance(points[i], points[p1], points[p2], points[p3]).abs();
        if dist > max_dist {
            max_dist = dist;
            p4 = i;
        }
    }
    if max_dist < EPS {
        return coplanar_hull(points, p1, p2, p3);
    }

    let mut faces = if point_to_plane_distance(points[p4], points[p1], points[p2], points[p3]) > 0.0 {
        vec![
            Face::new(p1, p3, p2),
            Face::new(p1, p2, p4),
            Face::new(p2, p3, p4),
            Face::new(p3, p1, p4),
        ]
    } else {
        vec![
            Face::new(p1, p2, p3),
            Face::new(p1, p4, p2),
            Face::new(p2, p4, p3),
            Face::new(p3, p4, p1),
        ]
    };

    let seeds = [p1, p2, p3, p4];
    let unassigned: Vec<usize> = (0..npoints).filter(|i| !seeds.contains(i)).collect();
    for face in &mut faces {
        face.assign_points(points, &unassigned);
    }

    let mut final_faces = Vec::new();
    let mut processed = HashSet::new();
    while let Some(face) = faces.pop() {
        let key = face.key();
        if processed.contains(&key) {
            continue;
        }
        processed.insert(key);

        let Some(apex) = face.farthest_point(points) else {
            final_faces.push(face);
            continue;
        };

        let mut visible = vec![face];
        let mut remaining = Vec::new();
        for other in faces.drain(..) {
            if other.signed_distance(points[apex]) > EPS {
                visible.push(other);
            } else {
                remaining.push(other);
            }
        }
        // Finished faces stay live: a later apex can still see one, and dropping it opens the horizon,
        // so the face count never stops growing (the scirs2 bug).
        final_faces.retain(|done: &Face| {
            let seen = done.signed_distance(points[apex]) > EPS;
            if seen {
                processed.remove(&done.key());
                visible.push(done.clone());
            }
            !seen
        });

        let mut horizon = Vec::new();
        for face in &visible {
            for edge in face.edges() {
                let reversed = (edge.1, edge.0);
                if !visible.iter().any(|f| f.edges().contains(&reversed)) {
                    horizon.push(edge);
                }
            }
        }

        let mut orphans: Vec<usize> = Vec::new();
        for face in &visible {
            for &pt in &face.outside_points {
                if pt != apex && !orphans.contains(&pt) {
                    orphans.push(pt);
                }
            }
        }

        for (e0, e1) in horizon {
            let mut new_face = Face::new(e0, e1, apex);
            new_face.assign_points(points, &orphans);
            remaining.push(new_face);
        }
        faces = remaining;
    }
    final_faces.into_iter().map(|face| face.vertices).collect()
}

/// Flat input: the 2D hull in the plane of the seed triangle, fanned from its first vertex and
/// wound along the seed triangle's normal.
fn coplanar_hull(points: &[[f64; 3]], p1: usize, p2: usize, p3: usize) -> Vec<[usize; 3]> {
    let normal = cross(sub(points[p2], points[p1]), sub(points[p3], points[p1]));
    let drop = (0..3)
        .max_by(|&a, &b| normal[a].abs().total_cmp(&normal[b].abs()))
        .unwrap_or(2);
    let (u, v) = ((drop + 1) % 3, (drop + 2) % 3);
    let project = |i: usize| [points[i][u], points[i][v]];

    let mut order: Vec<usize> = (0..points.len()).collect();
    order.sort_by(|&a, &b| {
        let (pa, pb) = (project(a), project(b));
        pa[0].total_cmp(&pb[0]).then(pa[1].total_cmp(&pb[1])).then(a.cmp(&b))
    });

    // Andrew's monotone chain; collinear boundary points are dropped.
    let turn = |o: usize, a: usize, b: usize| {
        let (o, a, b) = (project(o), project(a), project(b));
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let mut hull: Vec<usize> = Vec::new();
    for pass in [order.clone(), order.into_iter().rev().collect()] {
        let start = hull.len();
        for i in pass {
            while hull.len() >= start + 2 && turn(hull[hull.len() - 2], hull[hull.len() - 1], i) <= 0.0 {
                hull.pop();
            }
            hull.push(i);
        }
        hull.pop();
    }

    // (u, v, drop) is a cyclic permutation of (x, y, z), so the chain winds along +drop.
    if normal[drop] < 0.0 {
        hull.reverse();
    }
    (1..hull.len().saturating_sub(1))
        .map(|i| [hull[0], hull[i], hull[i + 1]])
        .collect()
}

#[derive(Clone)]
struct Face {
    vertices: [usize; 3],
    outside_points: Vec<usize>,
    normal: [f64; 3],
    offset: f64,
}

impl Face {
    fn new(v0: usize, v1: usize, v2: usize) -> Self {
        Face { vertices: [v0, v1, v2], outside_points: Vec::new(), normal: [0.0; 3], offset: 0.0 }
    }

    fn compute_normal(&mut self, points: &[[f64; 3]]) {
        let p0 = points[self.vertices[0]];
        let p1 = points[self.vertices[1]];
        let p2 = points[self.vertices[2]];
        let v1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let v2 = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
        self.normal = [
            v1[1] * v2[2] - v1[2] * v2[1],
            v1[2] * v2[0] - v1[0] * v2[2],
            v1[0] * v2[1] - v1[1] * v2[0],
        ];
        let len = (self.normal[0].powi(2) + self.normal[1].powi(2) + self.normal[2].powi(2)).sqrt();
        if len > EPS {
            self.normal[0] /= len;
            self.normal[1] /= len;
            self.normal[2] /= len;
        }
        self.offset = -(self.normal[0] * p0[0] + self.normal[1] * p0[1] + self.normal[2] * p0[2]);
    }

    fn signed_distance(&self, p: [f64; 3]) -> f64 {
        self.normal[0] * p[0] + self.normal[1] * p[1] + self.normal[2] * p[2] + self.offset
    }

    fn assign_points(&mut self, points: &[[f64; 3]], candidates: &[usize]) {
        self.compute_normal(points);
        self.outside_points.clear();
        for &idx in candidates {
            if self.signed_distance(points[idx]) > EPS {
                self.outside_points.push(idx);
            }
        }
    }

    fn farthest_point(&self, points: &[[f64; 3]]) -> Option<usize> {
        let mut max_dist = 0.0;
        let mut max_idx = *self.outside_points.first()?;
        for &idx in &self.outside_points {
            let dist = self.signed_distance(points[idx]);
            if dist > max_dist {
                max_dist = dist;
                max_idx = idx;
            }
        }
        Some(max_idx)
    }

    fn edges(&self) -> [(usize, usize); 3] {
        let [a, b, c] = self.vertices;
        [(a, b), (b, c), (c, a)]
    }

    fn key(&self) -> [usize; 3] {
        let mut v = self.vertices;
        v.sort();
        v
    }
}

fn distance_squared(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

fn point_to_line_distance(p: [f64; 3], l1: [f64; 3], l2: [f64; 3]) -> f64 {
    let d = [l2[0] - l1[0], l2[1] - l1[1], l2[2] - l1[2]];
    let v = [p[0] - l1[0], p[1] - l1[1], p[2] - l1[2]];
    let c = [v[1] * d[2] - v[2] * d[1], v[2] * d[0] - v[0] * d[2], v[0] * d[1] - v[1] * d[0]];
    let cross_len = (c[0].powi(2) + c[1].powi(2) + c[2].powi(2)).sqrt();
    let d_len = (d[0].powi(2) + d[1].powi(2) + d[2].powi(2)).sqrt();
    if d_len < EPS {
        return 0.0;
    }
    cross_len / d_len
}

fn point_to_plane_distance(p: [f64; 3], p1: [f64; 3], p2: [f64; 3], p3: [f64; 3]) -> f64 {
    let v1 = [p2[0] - p1[0], p2[1] - p1[1], p2[2] - p1[2]];
    let v2 = [p3[0] - p1[0], p3[1] - p1[1], p3[2] - p1[2]];
    let n = [v1[1] * v2[2] - v1[2] * v2[1], v1[2] * v2[0] - v1[0] * v2[2], v1[0] * v2[1] - v1[1] * v2[0]];
    let len = (n[0].powi(2) + n[1].powi(2) + n[2].powi(2)).sqrt();
    if len < EPS {
        return 0.0;
    }
    let d = [p[0] - p1[0], p[1] - p1[1], p[2] - p1[2]];
    (d[0] * n[0] + d[1] * n[1] + d[2] * n[2]) / len
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use scirs2_core::ndarray::Array2;
    use scirs2_spatial::convex_hull::ConvexHull;

    /// Triangles from scirs2 itself, or `None` when it took its flat/collinear shortcut.
    fn scirs2_triangles(points: &[[f64; 3]]) -> Option<Vec<[usize; 3]>> {
        let flat: Vec<f64> = points.iter().flatten().copied().collect();
        let array = Array2::from_shape_vec((points.len(), 3), flat).unwrap();
        let hull = ConvexHull::new(&array.view()).unwrap();
        hull.equations()?;
        Some(hull.simplices().iter().map(|s| [s[0], s[1], s[2]]).collect())
    }

    fn is_convex_hull(points: &[[f64; 3]], triangles: &[[usize; 3]]) -> bool {
        triangles.iter().all(|t| {
            let mut face = Face::new(t[0], t[1], t[2]);
            face.compute_normal(points);
            points.iter().all(|&p| face.signed_distance(p) <= 1e-9)
        })
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    #[test]
    fn matches_scirs2_exactly_on_non_flat_input() {
        let mut rng = Lcg(0x5eed);
        let mut clouds: Vec<Vec<[f64; 3]>> = Vec::new();
        for n in [4, 5, 6, 8, 12, 20, 50, 120, 300] {
            for _ in 0..20 {
                clouds.push((0..n).map(|_| [rng.next() * 10.0 - 5.0, rng.next() * 3.0, rng.next() * 7.0]).collect());
                clouds.push(
                    (0..n)
                        .map(|_| [(rng.next() * 4.0).floor(), (rng.next() * 4.0).floor(), (rng.next() * 4.0).floor()])
                        .collect(),
                );
            }
        }
        let cube: Vec<[f64; 3]> = (0..8)
            .map(|i| [(i & 1) as f64, ((i >> 1) & 1) as f64, ((i >> 2) & 1) as f64])
            .collect();
        clouds.push(cube);
        clouds.push(crate::geometry::preview::sphere_from_center([1.0, 2.0, 3.0], 2.0, 1.0, 12, 8).vertices);

        let mut compared = 0;
        for points in &clouds {
            if let Some(expected) = scirs2_triangles(points) {
                let triangles = quickhull_3d(points);
                assert!(is_convex_hull(points, &triangles), "points: {points:?}");
                // scirs2 sometimes leaves points outside its hull (it never re-tests finished faces).
                if is_convex_hull(points, &expected) {
                    assert_eq!(triangles, expected, "points: {points:?}");
                }
                compared += 1;
            }
        }
        assert!(compared > clouds.len() / 2, "only {compared} of {} clouds were non-flat", clouds.len());
    }

    #[test]
    fn flat_input_returns_the_whole_polygon_wound_along_the_seed_normal() {
        // A tilted square with an interior point and a mid-edge point; scirs2 returns a single seed triangle here.
        let tilt = |x: f64, y: f64| [x, y, 0.5 * x + 0.25 * y];
        let points = vec![tilt(0.0, 0.0), tilt(2.0, 0.0), tilt(2.0, 2.0), tilt(0.0, 2.0), tilt(1.0, 1.0), tilt(1.0, 0.0)];
        assert_eq!(scirs2_triangles(&points), None);

        let triangles = quickhull_3d(&points);
        assert_eq!(triangles.len(), 2);
        let used: HashSet<usize> = triangles.iter().flatten().copied().collect();
        assert_eq!(used, HashSet::from([0, 1, 2, 3]));

        let area = |t: &[usize; 3]| {
            let n = cross(sub(points[t[1]], points[t[0]]), sub(points[t[2]], points[t[0]]));
            n.iter().map(|c| c * c).sum::<f64>().sqrt() / 2.0
        };
        let total: f64 = triangles.iter().map(area).sum();
        assert!((total - 4.0 * (1.0f64 + 0.25 + 0.0625).sqrt()).abs() < 1e-9);

        let seed_normal_z = |t: &[usize; 3]| cross(sub(points[t[1]], points[t[0]]), sub(points[t[2]], points[t[0]]))[2];
        let signs: HashSet<bool> = triangles.iter().map(|t| seed_normal_z(t) > 0.0).collect();
        assert_eq!(signs.len(), 1, "fan triangles must share one winding");
    }

}
