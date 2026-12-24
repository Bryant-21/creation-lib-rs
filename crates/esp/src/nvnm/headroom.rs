//! Per-triangle headroom (`BSNavmeshTriangle` height, `FLT_MAX` = nothing overhead) for converted navmeshes.
//!
//! Gamebryo Fallout and Skyrim (NVNM v12) store no headroom, so their v15 geometry has `FLT_MAX` everywhere. FO4 reads it when it
//! puts a loading actor on a navmesh (`BSNavmesh::IsPointInsideTriangle`): a point above a triangle by no
//! more than its height counts as on it, and the first navmesh of the cell with such a triangle wins
//! (`BSPathingLocation::ResolveToClosestNavmeshAndTriangle`). With `FLT_MAX` a ground triangle under a
//! separate upper navmesh claims every actor standing above it: Megaton's Stockholm loaded onto the
//! ground under his gate deck. Vanilla stores the clearance up to what is overhead; here the overhead is
//! the walkable navmesh above, which is what tells two stacked levels apart.
//!
//! shortcut: only navmeshes of the same cell count as overhead; a level whose upper navmesh belongs to a
//! neighbouring cell keeps `FLT_MAX` (upgrade by binning the whole worldspace if such a case shows up).

use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;

use super::{NvnmParent, NvnmPayload, parse_nvnm, write_nvnm};

const BIN: f32 = 256.0;
/// Shapes that only touch in plan (shared edges of a ramp) do not count as one over the other.
const OVERLAP_EPSILON: f32 = 0.5;

struct Tri {
    mesh: u32,
    index: usize,
    points: [[f32; 2]; 3],
    min_z: f32,
    max_z: f32,
    lo: [f32; 2],
    hi: [f32; 2],
}

/// Writes the clearance to the lowest overlapping triangle wholly above each triangle (its lowest vertex
/// minus this one's highest, a conservative bound). Returns how many triangles got a finite height.
pub fn fill_headroom<S: BuildHasher>(converted: &mut HashMap<u32, Vec<u8>, S>) -> usize {
    let mut cells: BTreeMap<(u32, i64), Vec<(u32, NvnmPayload)>> = BTreeMap::new();
    let mut ids: Vec<u32> = converted.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let Ok(payload) = parse_nvnm(&converted[&id]) else { continue };
        let key = match payload.parent {
            NvnmParent::Interior { cell } => (0, i64::from(cell)),
            NvnmParent::Exterior { world, grid_x, grid_y } => (world, (i64::from(grid_x) << 16) | i64::from(grid_y as u16)),
        };
        cells.entry(key).or_default().push((id, payload));
    }
    let mut filled = 0;
    for meshes in cells.into_values() {
        if meshes.len() == 1 && meshes[0].1.triangles.len() < 2 {
            continue;
        }
        let heights = cell_headroom(&meshes);
        for (id, mut payload) in meshes {
            let mut changed = false;
            for (index, triangle) in payload.triangles.iter_mut().enumerate() {
                if let Some(&height) = heights.get(&(id, index)) {
                    triangle.cover_marker[0..4].copy_from_slice(&height.to_le_bytes());
                    changed = true;
                    filled += 1;
                }
            }
            if changed {
                converted.insert(id, write_nvnm(&payload));
            }
        }
    }
    filled
}

fn cell_headroom(meshes: &[(u32, NvnmPayload)]) -> HashMap<(u32, usize), f32> {
    let mut tris = Vec::new();
    for (id, payload) in meshes {
        for (index, triangle) in payload.triangles.iter().enumerate() {
            let Some(v) = triangle.vertices.map(|i| payload.vertices.get(usize::from(i)).copied()).into_iter().collect::<Option<Vec<_>>>() else {
                continue;
            };
            let points = [[v[0].x, v[0].y], [v[1].x, v[1].y], [v[2].x, v[2].y]];
            let (min_z, max_z) = (v[0].z.min(v[1].z).min(v[2].z), v[0].z.max(v[1].z).max(v[2].z));
            let lo = [points.iter().map(|p| p[0]).fold(f32::MAX, f32::min), points.iter().map(|p| p[1]).fold(f32::MAX, f32::min)];
            let hi = [points.iter().map(|p| p[0]).fold(f32::MIN, f32::max), points.iter().map(|p| p[1]).fold(f32::MIN, f32::max)];
            tris.push(Tri { mesh: *id, index, points, min_z, max_z, lo, hi });
        }
    }
    let bin = |v: f32| (v / BIN).floor() as i32;
    let mut bins: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for (n, t) in tris.iter().enumerate() {
        for bx in bin(t.lo[0])..=bin(t.hi[0]) {
            for by in bin(t.lo[1])..=bin(t.hi[1]) {
                bins.entry((bx, by)).or_default().push(n);
            }
        }
    }
    let mut heights = HashMap::new();
    for t in &tris {
        let mut best = f32::MAX;
        for bx in bin(t.lo[0])..=bin(t.hi[0]) {
            for by in bin(t.lo[1])..=bin(t.hi[1]) {
                for &n in bins.get(&(bx, by)).into_iter().flatten() {
                    let u = &tris[n];
                    let gap = u.min_z - t.max_z;
                    if gap > 0.0 && gap < best && overlap(t, u) {
                        best = gap;
                    }
                }
            }
        }
        if best < f32::MAX {
            heights.insert((t.mesh, t.index), best);
        }
    }
    heights
}

/// Plan-view overlap of two triangles by separating axes (each edge normal of both).
fn overlap(a: &Tri, b: &Tri) -> bool {
    if a.hi[0] <= b.lo[0] + OVERLAP_EPSILON || b.hi[0] <= a.lo[0] + OVERLAP_EPSILON || a.hi[1] <= b.lo[1] + OVERLAP_EPSILON || b.hi[1] <= a.lo[1] + OVERLAP_EPSILON {
        return false;
    }
    for shape in [&a.points, &b.points] {
        for k in 0..3 {
            let (p, q) = (shape[k], shape[(k + 1) % 3]);
            let (nx, ny) = (q[1] - p[1], p[0] - q[0]);
            let len = (nx * nx + ny * ny).sqrt();
            if len == 0.0 {
                return false;
            }
            let project = |s: &[[f32; 2]; 3]| s.iter().map(|v| (v[0] * nx + v[1] * ny) / len).fold((f32::MAX, f32::MIN), |(lo, hi), d| (lo.min(d), hi.max(d)));
            let (alo, ahi) = project(&a.points);
            let (blo, bhi) = project(&b.points);
            if ahi <= blo + OVERLAP_EPSILON || bhi <= alo + OVERLAP_EPSILON {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvnm::{NvnmGrid, NvnmTriangle, NvnmVertex};

    fn mesh(parent: NvnmParent, tris: &[[(f32, f32, f32); 3]]) -> Vec<u8> {
        let vertices = tris.iter().flatten().map(|&(x, y, z)| NvnmVertex { x, y, z }).collect();
        let triangles = (0..tris.len() as u16)
            .map(|t| {
                let mut cover_marker = [0u8; 9];
                cover_marker[0..4].copy_from_slice(&f32::MAX.to_le_bytes());
                cover_marker[5..7].copy_from_slice(&0x0800u16.to_le_bytes());
                NvnmTriangle { vertices: [t * 3, t * 3 + 1, t * 3 + 2], links: [-1; 3], cover_marker, flags: 0x0800 }
            })
            .collect();
        write_nvnm(&NvnmPayload {
            version: 15,
            flags: 0,
            parent,
            vertices,
            triangles,
            edge_links: Vec::new(),
            door_refs: Vec::new(),
            cover_array: Vec::new(),
            cover_triangle_mappings: Vec::new(),
            waypoints: Vec::new(),
            grid: NvnmGrid::default(),
        })
    }

    fn heights(bytes: &[u8]) -> Vec<f32> {
        parse_nvnm(bytes).unwrap().triangles.iter().map(|t| f32::from_le_bytes(t.cover_marker[0..4].try_into().unwrap())).collect()
    }

    /// Megaton's gate (cell -1,-6): a ground navmesh and a separate deck navmesh 680 units over part of it.
    #[test]
    fn ground_under_a_separate_upper_navmesh_gets_its_clearance() {
        let cell = NvnmParent::Exterior { world: 0x3C, grid_x: -1, grid_y: -6 };
        let other_cell = NvnmParent::Exterior { world: 0x3C, grid_x: 0, grid_y: -6 };
        let ground = mesh(cell, &[
            [(0.0, 0.0, 0.0), (400.0, 0.0, 10.0), (0.0, 400.0, 20.0)],     // under the deck
            [(1000.0, 0.0, 0.0), (1400.0, 0.0, 0.0), (1000.0, 400.0, 0.0)], // open sky
            [(400.0, 0.0, 10.0), (400.0, 400.0, 30.0), (0.0, 400.0, 20.0)], // shares an edge, lower than the deck
        ]);
        let deck = mesh(cell, &[[(100.0, 100.0, 700.0), (380.0, 100.0, 700.0), (100.0, 380.0, 710.0)]]);
        let elsewhere = mesh(other_cell, &[[(1050.0, 50.0, 500.0), (1300.0, 50.0, 500.0), (1050.0, 300.0, 500.0)]]);
        let mut converted = HashMap::from([(0xA, ground), (0xB, deck.clone()), (0xC, elsewhere.clone())]);

        assert_eq!(fill_headroom(&mut converted), 2);
        let g = heights(&converted[&0xA]);
        assert_eq!(g[0], 680.0, "deck's lowest vertex minus this triangle's highest");
        assert_eq!(g[1], f32::MAX, "nothing over it in its own cell");
        assert_eq!(g[2], 670.0);
        assert_eq!(converted[&0xB], deck, "the top level keeps FLT_MAX, bytes untouched");
        assert_eq!(converted[&0xC], elsewhere);
    }
}
