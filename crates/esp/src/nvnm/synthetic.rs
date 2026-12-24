//! Deterministic navmeshes generated in code, for tests that need realistic NVNM
//! payloads (every section populated, grid cells filled) without game data.

use std::collections::HashMap;

use super::types::{
    NvnmCoverEntry, NvnmCoverTriangleMapping, NvnmDoorRef, NvnmEdgeLink, NvnmGrid, NvnmGridCell,
    NvnmParent, NvnmPayload, NvnmTriangle, NvnmVertex, NvnmWaypoint,
};

/// Shape of a generated flat mesh: `cols` x `rows` quads, two triangles each.
#[derive(Debug, Clone)]
pub struct SyntheticMeshSpec {
    pub parent: NvnmParent,
    pub cols: u16,
    pub rows: u16,
    pub quad_size: f32,
    pub origin: (f32, f32),
    /// Edge links to other navmeshes, hung on the southern boundary edges.
    pub edge_links: usize,
    pub door_refs: usize,
    pub cover: usize,
    pub waypoints: usize,
    /// 0 = no grid.
    pub grid_divisor: u32,
}

impl Default for SyntheticMeshSpec {
    fn default() -> Self {
        Self {
            parent: NvnmParent::Interior { cell: 0x0000_0801 },
            cols: 2,
            rows: 2,
            quad_size: 64.0,
            origin: (0.0, 0.0),
            edge_links: 0,
            door_refs: 0,
            cover: 0,
            waypoints: 0,
            grid_divisor: 0,
        }
    }
}

pub const SYNTHETIC_EDGE_LINK_NAVMESH: u32 = 0x0000_0A00;
pub const SYNTHETIC_DOOR_FORM_ID: u32 = 0x0000_0B00;

/// A valid FO4 (v15) payload with consistent triangle adjacency, edge links,
/// doors, cover, waypoints and a bucketed grid.
pub fn synthetic_fo4_payload(spec: &SyntheticMeshSpec) -> NvnmPayload {
    let stride = spec.cols as usize + 1;
    let mut vertices = Vec::with_capacity(stride * (spec.rows as usize + 1));
    for j in 0..=spec.rows as usize {
        for i in 0..stride {
            vertices.push(NvnmVertex {
                x: spec.origin.0 + i as f32 * spec.quad_size,
                y: spec.origin.1 + j as f32 * spec.quad_size,
                z: 8.0 * (i % 3) as f32 + 4.0 * (j % 2) as f32,
            });
        }
    }

    let mut triangles = Vec::new();
    for j in 0..spec.rows as usize {
        for i in 0..spec.cols as usize {
            let v00 = (j * stride + i) as u16;
            let v10 = v00 + 1;
            let v01 = v00 + stride as u16;
            let v11 = v01 + 1;
            for vertices in [[v00, v10, v11], [v00, v11, v01]] {
                triangles.push(NvnmTriangle {
                    vertices,
                    links: [-1; 3],
                    cover_marker: [0; 9],
                    flags: 0,
                });
            }
        }
    }

    let mut open_edges: HashMap<(u16, u16), (usize, usize)> = HashMap::new();
    for (index, triangle) in triangles.iter().enumerate() {
        for edge in 0..3 {
            let from = triangle.vertices[edge];
            let to = triangle.vertices[(edge + 1) % 3];
            open_edges.insert((from, to), (index, edge));
        }
    }
    let adjacency: Vec<(usize, usize, i16)> = open_edges
        .iter()
        .filter_map(|(&(from, to), &(index, edge))| {
            open_edges
                .get(&(to, from))
                .map(|&(other, _)| (index, edge, other as i16))
        })
        .collect();
    for (index, edge, other) in adjacency {
        triangles[index].links[edge] = other;
    }

    let mut edge_links = Vec::new();
    let mut boundary_south: Vec<(usize, usize)> = Vec::new();
    for (index, triangle) in triangles.iter().enumerate() {
        for edge in 0..3 {
            let from = vertices[triangle.vertices[edge] as usize];
            let to = vertices[triangle.vertices[(edge + 1) % 3] as usize];
            if triangle.links[edge] == -1 && from.y == spec.origin.1 && to.y == spec.origin.1 {
                boundary_south.push((index, edge));
            }
        }
    }
    for (k, &(index, edge)) in boundary_south.iter().take(spec.edge_links).enumerate() {
        let mut row = [0u8; 11];
        row[4..8].copy_from_slice(&(SYNTHETIC_EDGE_LINK_NAVMESH + k as u32).to_le_bytes());
        row[8..10].copy_from_slice(&(k as i16).to_le_bytes());
        row[10] = (edge % 3) as u8;
        edge_links.push(NvnmEdgeLink { row });
        triangles[index].links[edge] = k as i16;
        triangles[index].flags |= 1 << edge;
    }

    for (index, triangle) in triangles.iter_mut().enumerate() {
        triangle.flags |= 0x0200 * (index as u16 % 2);
        triangle.cover_marker[0..4].copy_from_slice(&f32::MAX.to_le_bytes());
        triangle.cover_marker[5..7].copy_from_slice(&triangle.flags.to_le_bytes());
    }

    let door_refs = (0..spec.door_refs)
        .map(|k| NvnmDoorRef {
            triangle_index: (k * 2) as i16,
            padding: [0x01, 0x02, 0x03, k as u8],
            door_ref_form_id: SYNTHETIC_DOOR_FORM_ID + k as u32,
        })
        .collect();

    let cover_array = (0..spec.cover)
        .map(|k| NvnmCoverEntry {
            vertex_1: k as u16,
            vertex_2: k as u16 + 1,
            data_byte_1: 0x10 + k as u8,
            data_byte_2: 0x08,
            data_byte_3: 0x00,
            data_byte_4: 0x80,
        })
        .collect();
    let cover_triangle_mappings = (0..spec.cover)
        .map(|k| NvnmCoverTriangleMapping {
            cover: k as u16,
            triangle: (k % triangles.len().max(1)) as i16,
        })
        .collect();

    let waypoints = (0..spec.waypoints)
        .map(|k| {
            let triangle = triangles[k % triangles.len().max(1)];
            let [a, b, c] = triangle.vertices.map(|v| vertices[v as usize]);
            NvnmWaypoint {
                x: (a.x + b.x + c.x) / 3.0,
                y: (a.y + b.y + c.y) / 3.0,
                z: (a.z + b.z + c.z) / 3.0,
                triangle: (k % triangles.len().max(1)) as i16,
                flags: k as u32,
            }
        })
        .collect();

    let grid = if spec.grid_divisor == 0 {
        NvnmGrid::default()
    } else {
        synthetic_grid(&vertices, &triangles, spec.grid_divisor)
    };

    NvnmPayload {
        version: 15,
        flags: 0x0000_5A5A,
        parent: spec.parent,
        vertices,
        triangles,
        edge_links,
        door_refs,
        cover_array,
        cover_triangle_mappings,
        waypoints,
        grid,
    }
}

fn synthetic_grid(vertices: &[NvnmVertex], triangles: &[NvnmTriangle], divisor: u32) -> NvnmGrid {
    let fold = |pick: fn(&NvnmVertex) -> f32, init: f32, merge: fn(f32, f32) -> f32| {
        vertices.iter().map(pick).fold(init, merge)
    };
    let (min_x, max_x) = (fold(|v| v.x, f32::MAX, f32::min), fold(|v| v.x, f32::MIN, f32::max));
    let (min_y, max_y) = (fold(|v| v.y, f32::MAX, f32::min), fold(|v| v.y, f32::MIN, f32::max));
    let (min_z, max_z) = (fold(|v| v.z, f32::MAX, f32::min), fold(|v| v.z, f32::MIN, f32::max));
    let size_x = (max_x - min_x) / divisor as f32;
    let size_y = (max_y - min_y) / divisor as f32;

    let mut cells = vec![NvnmGridCell::default(); (divisor * divisor) as usize];
    for (index, triangle) in triangles.iter().enumerate() {
        let points = triangle.vertices.map(|v| vertices[v as usize]);
        let bucket = |value: f32, min: f32, size: f32| {
            (((value - min) / size).floor().max(0.0) as u32).min(divisor - 1)
        };
        let lo_x = points.iter().map(|p| bucket(p.x, min_x, size_x)).min().unwrap();
        let hi_x = points.iter().map(|p| bucket(p.x, min_x, size_x)).max().unwrap();
        let lo_y = points.iter().map(|p| bucket(p.y, min_y, size_y)).min().unwrap();
        let hi_y = points.iter().map(|p| bucket(p.y, min_y, size_y)).max().unwrap();
        for y in lo_y..=hi_y {
            for x in lo_x..=hi_x {
                cells[(y * divisor + x) as usize].triangle_indices.push(index as i16);
            }
        }
    }

    NvnmGrid {
        divisor,
        grid_size_x: size_x,
        grid_size_y: size_y,
        bounds_min_x: min_x,
        bounds_min_y: min_y,
        bounds_min_z: min_z,
        bounds_max_x: max_x,
        bounds_max_y: max_y,
        bounds_max_z: max_z,
        cells,
    }
}

/// The same mesh serialized in Skyrim SE's NVNM v12 row layout (16-byte
/// triangles, 10-byte edge links, counted cover-triangle list).
pub fn synthetic_skyrim_v12_bytes(payload: &NvnmPayload) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&12u32.to_le_bytes());
    out.extend_from_slice(&payload.flags.to_le_bytes());
    match payload.parent {
        NvnmParent::Interior { cell } => {
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&cell.to_le_bytes());
        }
        NvnmParent::Exterior { world, grid_x, grid_y } => {
            out.extend_from_slice(&world.to_le_bytes());
            out.extend_from_slice(&grid_y.to_le_bytes());
            out.extend_from_slice(&grid_x.to_le_bytes());
        }
    }
    out.extend_from_slice(&(payload.vertices.len() as u32).to_le_bytes());
    for v in &payload.vertices {
        for component in [v.x, v.y, v.z] {
            out.extend_from_slice(&component.to_le_bytes());
        }
    }
    out.extend_from_slice(&(payload.triangles.len() as u32).to_le_bytes());
    for t in &payload.triangles {
        for vertex in t.vertices {
            out.extend_from_slice(&vertex.to_le_bytes());
        }
        for link in t.links {
            out.extend_from_slice(&link.to_le_bytes());
        }
        out.extend_from_slice(&t.flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&(payload.edge_links.len() as u32).to_le_bytes());
    for edge in &payload.edge_links {
        out.extend_from_slice(&edge.row[0..10]);
    }
    out.extend_from_slice(&(payload.door_refs.len() as u32).to_le_bytes());
    for door in &payload.door_refs {
        out.extend_from_slice(&door.triangle_index.to_le_bytes());
        out.extend_from_slice(&door.padding);
        out.extend_from_slice(&door.door_ref_form_id.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&payload.grid.divisor.to_le_bytes());
    if payload.grid.divisor > 0 {
        let grid = &payload.grid;
        for value in [
            grid.grid_size_x,
            grid.grid_size_y,
            grid.bounds_min_x,
            grid.bounds_min_y,
            grid.bounds_min_z,
            grid.bounds_max_x,
            grid.bounds_max_y,
            grid.bounds_max_z,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for cell in &grid.cells {
            out.extend_from_slice(&(cell.triangle_indices.len() as u32).to_le_bytes());
            for index in &cell.triangle_indices {
                out.extend_from_slice(&index.to_le_bytes());
            }
        }
    }
    out
}
