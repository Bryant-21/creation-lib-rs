use super::{CmAabb, CompressedMeshSection, HavokError, HavokResult, pack_vertex_21_21_22};
use std::collections::HashMap;

pub(super) fn bounds(vertices: impl Iterator<Item = [f32; 3]>) -> CmAabb {
    let mut bounds = CmAabb {
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
    };
    for position in vertices {
        for (axis, value) in position.into_iter().enumerate() {
            bounds.min[axis] = bounds.min[axis].min(value);
            bounds.max[axis] = bounds.max[axis].max(value);
        }
    }
    bounds
}

pub(super) struct VertexGrid {
    domain: CmAabb,
    pub scale: [f32; 3],
    limits: [u32; 3],
}

impl VertexGrid {
    pub fn new(domain: CmAabb, shared: bool) -> Self {
        let mut limits = if shared {
            [0x1F_FFFF, 0x1F_FFFF, 0x3F_FFFF]
        } else {
            [2047, 2047, 1023]
        };
        let scale = std::array::from_fn(|axis| {
            let extent = domain.max[axis] - domain.min[axis];
            let scale = extent / limits[axis] as f32;
            if !shared && extent == 0.0 {
                1.0
            } else if !shared && domain.min[axis] + limits[axis] as f32 * scale > domain.max[axis] {
                scale.next_down()
            } else {
                scale
            }
        });
        // Shared vertices derive their scale from the domain, so rounding can put the last cell outside it.
        for axis in 0..3 {
            if domain.min[axis] == domain.max[axis] {
                limits[axis] = 0;
            }
            while limits[axis] > 0
                && domain.min[axis] + limits[axis] as f32 * scale[axis] > domain.max[axis]
            {
                limits[axis] -= 1;
            }
        }
        Self {
            domain,
            scale,
            limits,
        }
    }

    pub fn encode(&self, vertex: [f32; 3]) -> ([u32; 3], [f32; 3]) {
        let mut xyz = [0; 3];
        let decoded = std::array::from_fn(|axis| {
            let base = self.domain.min[axis];
            let step = self.scale[axis];
            if step > 0.0 {
                xyz[axis] = ((vertex[axis] - base) / step)
                    .round()
                    .clamp(0.0, self.limits[axis] as f32) as u32;
            }
            base + xyz[axis] as f32 * step
        });
        (xyz, decoded)
    }
}

fn position_key(vertex: [f32; 3]) -> [u32; 3] {
    vertex.map(|axis| if axis == 0.0 { 0 } else { axis.to_bits() })
}

const PAGE_SIZE: usize = 1 << 16;

pub(super) struct SharedVertices {
    grid: VertexGrid,
    indices: HashMap<[u32; 3], usize>,
    pub packed: Vec<u64>,
    pub page: u8,
}

impl SharedVertices {
    pub fn new(sections: &[CompressedMeshSection], domain: CmAabb) -> Self {
        let mut indices = HashMap::new();
        if sections.len() > 1 {
            for (i, section) in sections.iter().enumerate() {
                for &vertex in &section.vertices {
                    let owner = indices.entry(position_key(vertex)).or_insert(i);
                    if *owner != i {
                        *owner = usize::MAX;
                    }
                }
            }
            indices.retain(|_, owner| *owner == usize::MAX);
            indices.shrink_to_fit();
        }
        Self {
            grid: VertexGrid::new(domain, true),
            indices,
            packed: Vec::new(),
            page: 0,
        }
    }

    pub fn active(&mut self) -> Option<&mut Self> {
        (!self.indices.is_empty()).then_some(self)
    }

    pub fn begin_section(&mut self, vertices: &[[f32; 3]]) -> HavokResult<()> {
        let page_end = (usize::from(self.page) + 1) * PAGE_SIZE;
        if self.packed.len() + vertices.len() <= page_end {
            return Ok(());
        }
        let page_start = page_end - PAGE_SIZE;
        let needed = vertices
            .iter()
            .filter(|&&v| {
                self.indices
                    .get(&position_key(v))
                    .is_some_and(|&index| index == usize::MAX || index < page_start)
            })
            .count();
        if self.packed.len() + needed > page_end {
            self.page = self.page.checked_add(1).ok_or_else(|| {
                HavokError::InvalidInput("compressed mesh exceeds 256 shared vertex pages".into())
            })?;
            self.packed.resize(page_end, 0);
        }
        Ok(())
    }

    pub fn encode(&mut self, vertex: [f32; 3]) -> Option<(u16, [f32; 3])> {
        let index = self.indices.get_mut(&position_key(vertex))?;
        let (q, decoded) = self.grid.encode(vertex);
        let page_start = usize::from(self.page) * PAGE_SIZE;
        if *index == usize::MAX || *index < page_start {
            *index = self.packed.len();
            self.packed
                .push(pack_vertex_21_21_22(q[0].into(), q[1].into(), q[2].into()));
        }
        Some(((*index - page_start) as u16, decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_a_page_reencodes_old_boundary_vertices_identically() {
        let a = [0.125, 0.5, 0.75];
        let b = [1., 1., 1.];
        let section = CompressedMeshSection {
            vertices: vec![a, b],
            triangles: Vec::new(),
        };
        let mut pool = SharedVertices::new(
            &[section.clone(), section],
            CmAabb {
                min: [0.; 3],
                max: [1.; 3],
            },
        );
        let (index, before) = pool.encode(a).unwrap();
        assert_eq!(index, 0);
        pool.packed.resize(PAGE_SIZE, 0);
        pool.begin_section(&[a, b]).unwrap();
        assert_eq!(pool.page, 1);
        assert_eq!(pool.encode(a), Some((0, before)));
        assert_eq!(pool.packed[0], pool.packed[PAGE_SIZE]);
        assert_eq!(pool.encode(b).unwrap().0, 1);
    }
}
