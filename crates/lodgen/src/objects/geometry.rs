use std::collections::HashMap;

use crate::descriptors::BBox;

#[derive(Clone)]
pub struct LodGeometry {
    pub vertices: Vec<[f32; 3]>,
    pub uvcoords: Vec<[f32; 2]>,
    pub normals: Vec<[f32; 3]>,
    pub tangents: Vec<[f32; 3]>,
    pub bitangents: Vec<[f32; 3]>,
    pub vertex_colors: Vec<[f32; 4]>,
    pub triangles: Vec<[u32; 3]>,
    pub bbox: BBox,
}

impl Default for LodGeometry {
    fn default() -> Self {
        Self::new()
    }
}

impl LodGeometry {
    pub fn new() -> Self {
        Self {
            vertices: Vec::new(),
            uvcoords: Vec::new(),
            normals: Vec::new(),
            tangents: Vec::new(),
            bitangents: Vec::new(),
            vertex_colors: Vec::new(),
            triangles: Vec::new(),
            bbox: BBox::empty(),
        }
    }

    pub fn num_vertices(&self) -> usize {
        self.vertices.len()
    }

    pub fn num_triangles(&self) -> usize {
        self.triangles.len()
    }

    pub fn has_vertex_colors(&self) -> bool {
        !self.vertex_colors.is_empty()
    }

    pub fn has_normals(&self) -> bool {
        !self.normals.is_empty()
    }

    pub fn has_tangents(&self) -> bool {
        !self.tangents.is_empty()
    }

    pub fn update_bbox(&mut self) {
        let mut bbox = BBox::empty();
        for &v in &self.vertices {
            bbox.grow_vertex(v);
        }
        self.bbox = bbox;
    }

    pub fn set_uvcoords(&mut self, uvs: Vec<[f32; 2]>) {
        self.uvcoords = uvs;
    }

    pub fn remove_duplicate(&mut self, high: bool) {
        let map = self.duplicate_map(if high { 0.001 } else { 0.005 });
        if map.iter().all(Option::is_none) {
            return;
        }
        if !self.triangles.is_empty() {
            for corner in self.triangles.iter_mut().flatten() {
                if let Some(&Some(target)) = map.get(*corner as usize) {
                    *corner = target;
                }
            }
            self.remove_unused();
            return;
        }
        let keep_tangent_frame = !self.normals.is_empty() && !self.tangents.is_empty();
        retain_unmapped(&mut self.vertices, &map);
        retain_unmapped(&mut self.normals, &map);
        retain_unmapped(&mut self.uvcoords, &map);
        retain_unmapped(&mut self.vertex_colors, &map);
        if keep_tangent_frame {
            retain_unmapped(&mut self.tangents, &map);
            retain_unmapped(&mut self.bitangents, &map);
        } else {
            self.tangents.clear();
            self.bitangents.clear();
        }
    }

    pub fn remove_unused(&mut self) {
        if self.triangles.is_empty() {
            return;
        }
        let mut remap = vec![u32::MAX; self.vertices.len()];
        let mut order = Vec::new();
        for corner in self.triangles.iter_mut().flatten() {
            let old = *corner as usize;
            if remap[old] == u32::MAX {
                remap[old] = order.len() as u32;
                order.push(old);
            }
            *corner = remap[old];
        }
        self.vertices = gather(&self.vertices, &order);
        self.uvcoords = gather(&self.uvcoords, &order);
        self.vertex_colors = gather(&self.vertex_colors, &order);
        self.normals = gather(&self.normals, &order);
        if self.tangents.is_empty() {
            self.bitangents.clear();
        } else {
            self.tangents = gather(&self.tangents, &order);
            self.bitangents = gather(&self.bitangents, &order);
        }
        self.update_bbox();
    }

    pub fn optimize(&mut self) {
        self.remove_unused();
    }

    /// For each vertex, the lowest earlier vertex it welds to (the first match of a full pairwise scan).
    fn duplicate_map(&self, uv_tolerance: f32) -> Vec<Option<u32>> {
        let count = self.vertices.len();
        let mut map = vec![None; count];
        // Any pair that passes differs by < 1 per axis, so a unit grid finds the same first match as a full scan.
        let gridded = self.vertices.iter().flatten().all(|c| c.abs() < 1.0e9);
        if !gridded {
            for i in 0..count {
                map[i] = (0..i).find(|&j| self.welds(i, j, uv_tolerance)).map(|j| j as u32);
            }
            return map;
        }
        let mut grid: HashMap<[i32; 3], Vec<u32>> = HashMap::new();
        for i in 0..count {
            let cell = self.vertices[i].map(|c| c.floor() as i32);
            let mut best: Option<u32> = None;
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        let Some(members) = grid.get(&[cell[0] + dx, cell[1] + dy, cell[2] + dz]) else { continue };
                        let found = members
                            .iter()
                            .take_while(|&&j| best.is_none_or(|b| j < b))
                            .find(|&&j| self.welds(i, j as usize, uv_tolerance));
                        if let Some(&j) = found {
                            best = Some(j);
                        }
                    }
                }
            }
            map[i] = best;
            grid.entry(cell).or_default().push(i as u32);
        }
        map
    }

    fn welds(&self, i: usize, j: usize, uv_tolerance: f32) -> bool {
        // Written as "not greater" so a NaN difference never separates two vertices.
        let near = |a: &[f32], b: &[f32], tolerance: f32| a.iter().zip(b).all(|(a, b)| !((a - b).abs() > tolerance));
        near(&self.vertices[i], &self.vertices[j], 0.5)
            && (self.normals.is_empty() || near(&self.normals[i], &self.normals[j], 0.1))
            && (self.uvcoords.is_empty() || near(&self.uvcoords[i], &self.uvcoords[j], uv_tolerance))
            && (self.vertex_colors.is_empty() || near(&self.vertex_colors[i][..3], &self.vertex_colors[j][..3], 0.15))
    }
}

fn retain_unmapped<T>(values: &mut Vec<T>, map: &[Option<u32>]) {
    let mut index = 0;
    values.retain(|_| {
        let keep = !matches!(map.get(index), Some(Some(_)));
        index += 1;
        keep
    });
}

fn gather<T: Copy>(values: &[T], order: &[usize]) -> Vec<T> {
    if values.is_empty() { Vec::new() } else { order.iter().map(|&k| values[k]).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> LodGeometry {
        let mut g = LodGeometry::new();
        g.vertices = vertices.to_vec();
        g.triangles = triangles.to_vec();
        g
    }

    #[test]
    fn remove_duplicate_low_welds_within_tolerance() {
        let mut g = mesh(&[[0.0; 3], [0.4, 0.0, 0.0], [2.0, 0.0, 0.0]], &[[0, 1, 2], [1, 2, 0]]);
        g.normals = vec![[0.0, 0.0, 1.0]; 3];
        g.uvcoords = vec![[0.0, 0.0], [0.004, 0.0], [0.5, 0.5]];
        g.remove_duplicate(false);
        assert_eq!(g.vertices, vec![[0.0; 3], [2.0, 0.0, 0.0]]);
        assert_eq!(g.triangles, vec![[0, 0, 1], [0, 1, 0]]);
    }

    #[test]
    fn remove_unused_renumbers_in_first_use_order() {
        let vertices: Vec<[f32; 3]> = (0..8).map(|i| [i as f32 * 10.0, 0.0, 0.0]).collect();
        let mut g = mesh(&vertices, &[[5, 2, 5], [2, 7, 0]]);
        g.remove_unused();
        assert_eq!(g.triangles, vec![[0, 1, 0], [1, 2, 3]]);
        assert_eq!(g.vertices, vec![[50.0, 0.0, 0.0], [20.0, 0.0, 0.0], [70.0, 0.0, 0.0], [0.0; 3]]);
    }

    #[test]
    fn grid_weld_matches_full_scan() {
        // Positions on and around cell borders, near-equal attributes, so the first match is often not the nearest.
        let mut g = LodGeometry::new();
        for i in 0..400u32 {
            let f = i as f32;
            g.vertices.push([(f * 0.37) % 3.0 - 1.5, (f * 0.11) % 2.0 - 1.0, if i % 7 == 0 { -0.0 } else { (f * 0.05) % 1.0 }]);
            g.uvcoords.push([((i % 5) as f32) * 0.0009, 0.0]);
            g.normals.push([0.0, 0.0, if i % 3 == 0 { 1.0 } else { 0.95 }]);
        }
        let full: Vec<Option<u32>> =
            (0..g.vertices.len()).map(|i| (0..i).find(|&j| g.welds(i, j, 0.001)).map(|j| j as u32)).collect();
        assert_eq!(g.duplicate_map(0.001), full);
        assert!(full.iter().any(Option::is_some));
    }

    #[test]
    fn weld_without_triangles_drops_mapped_vertices() {
        let mut g = mesh(&[[0.0; 3], [0.1, 0.0, 0.0], [5.0, 0.0, 0.0]], &[]);
        g.tangents = vec![[1.0, 0.0, 0.0]; 3];
        g.bitangents = vec![[0.0, 1.0, 0.0]; 3];
        g.remove_duplicate(true);
        assert_eq!(g.vertices, vec![[0.0; 3], [5.0, 0.0, 0.0]]);
        assert!(g.tangents.is_empty() && g.bitangents.is_empty());
    }
}
