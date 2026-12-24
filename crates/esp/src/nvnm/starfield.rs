//! Starfield `NVNM` (version 17) codec.
//!
//! Measured on every NAVM in `Starfield.esm` (56570/56576 parse with zero trailing bytes; the 6 that
//! do not are navmesh-gen-cell records parented to cell `0x25`) against all 7894 `Fallout4.esm` NAVMs
//! (v15). The layout is FO4's with three differences:
//!
//! | section | FO4 v15 | Starfield v17 |
//! |---|---|---|
//! | vertex row | `f32 x,y,z` (12 bytes) | `f32 x,y,z` + `u32` flag (16 bytes) |
//! | cover edge row | 8 bytes | 12 bytes |
//! | after the grid | none | `u16, u16` trailer (`12, 8` on 55994/56570) |
//!
//! Everything else (header, 21-byte triangle rows, 11-byte edge links, 10-byte door portals, 4-byte
//! cover map rows, 18-byte waypoints, grid) is byte-identical. The vertex flag is 1 on 7.06M of the
//! 7.16M vertices that lie on an unlinked (`-1`) triangle edge and 0 on 2.79M of the 2.79M interior
//! vertices, i.e. it marks a mesh-border vertex.

use super::parser::NvnmError;
use super::types::{
    NvnmCoverTriangleMapping, NvnmDoorRef, NvnmEdgeLink, NvnmGrid, NvnmGridCell, NvnmParent,
    NvnmPayload, NvnmTriangle, NvnmVertex, NvnmWaypoint,
};

pub const STARFIELD_NVNM_VERSION: u32 = 17;
/// The trailer vanilla writes on 99% of its navmeshes.
pub const STARFIELD_NVNM_TRAILER: [u16; 2] = [12, 8];

/// A Starfield NVNM: the FO4-shaped payload (`cover_array` unused) plus the v17-only fields.
#[derive(Debug, Clone, PartialEq)]
pub struct StarfieldNvnm {
    pub payload: NvnmPayload,
    /// One per vertex: 1 = the vertex lies on the mesh border.
    pub vertex_flags: Vec<u32>,
    /// Raw 12-byte cover edge rows: `u16 v0, u16 v1, u32 data, u32 extra` (bit layout in the
    /// conversion crate's `starfield_navmesh` phase).
    pub cover_edges: Vec<[u8; 12]>,
    pub trailer: [u16; 2],
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, label: &'static str) -> Result<&'a [u8], NvnmError> {
        let end = self.at.checked_add(n).filter(|end| *end <= self.bytes.len()).ok_or(NvnmError::Truncated {
            label,
            offset: self.at,
            need: n,
            have: self.bytes.len().saturating_sub(self.at),
        })?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }
    fn u16(&mut self, label: &'static str) -> Result<u16, NvnmError> {
        Ok(u16::from_le_bytes(self.take(2, label)?.try_into().unwrap()))
    }
    fn i16(&mut self, label: &'static str) -> Result<i16, NvnmError> {
        Ok(self.u16(label)? as i16)
    }
    fn u32(&mut self, label: &'static str) -> Result<u32, NvnmError> {
        Ok(u32::from_le_bytes(self.take(4, label)?.try_into().unwrap()))
    }
    fn f32(&mut self, label: &'static str) -> Result<f32, NvnmError> {
        Ok(f32::from_bits(self.u32(label)?))
    }
    /// A row count, bounded by the bytes left so a corrupt count cannot over-allocate.
    fn count(&mut self, row: usize, label: &'static str) -> Result<usize, NvnmError> {
        let n = self.u32(label)? as usize;
        if n.saturating_mul(row) > self.bytes.len() - self.at {
            return Err(NvnmError::Truncated { label, offset: self.at, need: n.saturating_mul(row), have: self.bytes.len() - self.at });
        }
        Ok(n)
    }
}

pub fn parse_starfield_nvnm(bytes: &[u8]) -> Result<StarfieldNvnm, NvnmError> {
    let mut r = Reader { bytes, at: 0 };
    let version = r.u32("version")?;
    if version != STARFIELD_NVNM_VERSION {
        return Err(NvnmError::Other(format!("Starfield NVNM version {version}, expected {STARFIELD_NVNM_VERSION}")));
    }
    let flags = r.u32("flags")?;
    let world = r.u32("parent world")?;
    let parent = if world == 0 {
        NvnmParent::Interior { cell: r.u32("parent cell")? }
    } else {
        let grid_y = r.i16("grid y")?;
        NvnmParent::Exterior { world, grid_x: r.i16("grid x")?, grid_y }
    };
    let n = r.count(16, "vertices")?;
    let (mut vertices, mut vertex_flags) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for _ in 0..n {
        vertices.push(NvnmVertex { x: r.f32("vertex x")?, y: r.f32("vertex y")?, z: r.f32("vertex z")? });
        vertex_flags.push(r.u32("vertex flag")?);
    }
    let n = r.count(21, "triangles")?;
    let mut triangles = Vec::with_capacity(n);
    for _ in 0..n {
        let vertices = [r.u16("tri v")?, r.u16("tri v")?, r.u16("tri v")?];
        let links = [r.i16("tri link")?, r.i16("tri link")?, r.i16("tri link")?];
        let cover_marker: [u8; 9] = r.take(9, "tri tail")?.try_into().unwrap();
        let flags = u16::from_le_bytes([cover_marker[5], cover_marker[6]]);
        triangles.push(NvnmTriangle { vertices, links, cover_marker, flags });
    }
    let n = r.count(11, "edge links")?;
    let edge_links = (0..n).map(|_| Ok(NvnmEdgeLink { row: r.take(11, "edge link")?.try_into().unwrap() })).collect::<Result<_, NvnmError>>()?;
    let n = r.count(10, "door portals")?;
    let mut door_refs = Vec::with_capacity(n);
    for _ in 0..n {
        let triangle_index = r.i16("door triangle")?;
        let padding = r.take(4, "door crc")?.try_into().unwrap();
        door_refs.push(NvnmDoorRef { triangle_index, padding, door_ref_form_id: r.u32("door ref")? });
    }
    let n = r.count(12, "cover edges")?;
    let cover_edges = (0..n).map(|_| Ok(r.take(12, "cover edge")?.try_into().unwrap())).collect::<Result<_, NvnmError>>()?;
    let n = r.count(4, "cover map")?;
    let mut cover_triangle_mappings = Vec::with_capacity(n);
    for _ in 0..n {
        cover_triangle_mappings.push(NvnmCoverTriangleMapping { cover: r.u16("cover")?, triangle: r.i16("cover triangle")? });
    }
    let n = r.count(18, "waypoints")?;
    let mut waypoints = Vec::with_capacity(n);
    for _ in 0..n {
        waypoints.push(NvnmWaypoint { x: r.f32("wp x")?, y: r.f32("wp y")?, z: r.f32("wp z")?, triangle: r.i16("wp tri")?, flags: r.u32("wp flags")? });
    }
    let divisor = r.u32("grid divisor")?;
    let mut grid = NvnmGrid { divisor, ..Default::default() };
    if divisor > 0 {
        let mut f = [0f32; 8];
        for v in &mut f {
            *v = r.f32("grid header")?;
        }
        [grid.grid_size_x, grid.grid_size_y, grid.bounds_min_x, grid.bounds_min_y, grid.bounds_min_z, grid.bounds_max_x, grid.bounds_max_y, grid.bounds_max_z] = f;
        let cells = (divisor as usize).checked_mul(divisor as usize).filter(|c| *c <= bytes.len() / 4).ok_or_else(|| NvnmError::Other(format!("grid divisor {divisor} too large")))?;
        for _ in 0..cells {
            let n = r.count(2, "grid cell")?;
            let triangle_indices = (0..n).map(|_| r.i16("grid tri")).collect::<Result<_, _>>()?;
            grid.cells.push(NvnmGridCell { triangle_indices });
        }
    }
    let trailer = [r.u16("trailer")?, r.u16("trailer")?];
    if r.at != bytes.len() {
        return Err(NvnmError::Other(format!("Starfield NVNM has {} trailing bytes", bytes.len() - r.at)));
    }
    let payload = NvnmPayload { version, flags, parent, vertices, triangles, edge_links, door_refs, cover_array: Vec::new(), cover_triangle_mappings, waypoints, grid };
    Ok(StarfieldNvnm { payload, vertex_flags, cover_edges, trailer })
}

/// Writes v17. `vertex_flags` shorter than the vertex list pads with 0.
pub fn write_starfield_nvnm(nvnm: &StarfieldNvnm) -> Vec<u8> {
    let p = &nvnm.payload;
    let mut out = Vec::new();
    let mut put = |b: &[u8]| out.extend_from_slice(b);
    put(&STARFIELD_NVNM_VERSION.to_le_bytes());
    put(&p.flags.to_le_bytes());
    match p.parent {
        NvnmParent::Interior { cell } => {
            put(&0u32.to_le_bytes());
            put(&cell.to_le_bytes());
        }
        NvnmParent::Exterior { world, grid_x, grid_y } => {
            put(&world.to_le_bytes());
            put(&grid_y.to_le_bytes());
            put(&grid_x.to_le_bytes());
        }
    }
    put(&(p.vertices.len() as u32).to_le_bytes());
    for (i, v) in p.vertices.iter().enumerate() {
        for c in [v.x, v.y, v.z] {
            put(&c.to_le_bytes());
        }
        put(&nvnm.vertex_flags.get(i).copied().unwrap_or(0).to_le_bytes());
    }
    put(&(p.triangles.len() as u32).to_le_bytes());
    for t in &p.triangles {
        for v in t.vertices {
            put(&v.to_le_bytes());
        }
        for l in t.links {
            put(&l.to_le_bytes());
        }
        let mut tail = t.cover_marker;
        tail[5..7].copy_from_slice(&t.flags.to_le_bytes());
        put(&tail);
    }
    put(&(p.edge_links.len() as u32).to_le_bytes());
    for e in &p.edge_links {
        put(&e.row);
    }
    put(&(p.door_refs.len() as u32).to_le_bytes());
    for d in &p.door_refs {
        put(&d.triangle_index.to_le_bytes());
        put(&d.padding);
        put(&d.door_ref_form_id.to_le_bytes());
    }
    put(&(nvnm.cover_edges.len() as u32).to_le_bytes());
    for c in &nvnm.cover_edges {
        put(c);
    }
    put(&(p.cover_triangle_mappings.len() as u32).to_le_bytes());
    for m in &p.cover_triangle_mappings {
        put(&m.cover.to_le_bytes());
        put(&m.triangle.to_le_bytes());
    }
    put(&(p.waypoints.len() as u32).to_le_bytes());
    for w in &p.waypoints {
        for c in [w.x, w.y, w.z] {
            put(&c.to_le_bytes());
        }
        put(&w.triangle.to_le_bytes());
        put(&w.flags.to_le_bytes());
    }
    let g = &p.grid;
    put(&g.divisor.to_le_bytes());
    if g.divisor > 0 {
        for c in [g.grid_size_x, g.grid_size_y, g.bounds_min_x, g.bounds_min_y, g.bounds_min_z, g.bounds_max_x, g.bounds_max_y, g.bounds_max_z] {
            put(&c.to_le_bytes());
        }
        for cell in &g.cells {
            put(&(cell.triangle_indices.len() as u32).to_le_bytes());
            for t in &cell.triangle_indices {
                put(&t.to_le_bytes());
            }
        }
    }
    put(&nvnm.trailer[0].to_le_bytes());
    put(&nvnm.trailer[1].to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One-triangle interior mesh with a door, cover edge, waypoint and 1x1 grid.
    fn sample() -> StarfieldNvnm {
        let tri = NvnmTriangle { vertices: [0, 1, 2], links: [-1, -1, -1], cover_marker: [0, 0, 0x7f, 0x7f, 0, 0, 0x0c, 0, 0], flags: 0x0c00 };
        StarfieldNvnm {
            payload: NvnmPayload {
                version: 17,
                flags: 0xA5E9_A03C,
                parent: NvnmParent::Interior { cell: 0x0100_0802 },
                vertices: vec![NvnmVertex { x: 0.0, y: 0.0, z: 0.0 }, NvnmVertex { x: 1.0, y: 0.0, z: 0.0 }, NvnmVertex { x: 0.0, y: 1.0, z: 0.0 }],
                triangles: vec![tri],
                edge_links: vec![],
                door_refs: vec![NvnmDoorRef { triangle_index: 0, padding: 0xE48B_73F3u32.to_le_bytes(), door_ref_form_id: 0x0100_0900 }],
                cover_array: vec![],
                cover_triangle_mappings: vec![NvnmCoverTriangleMapping { cover: 3, triangle: 0 }],
                waypoints: vec![NvnmWaypoint { x: 0.2, y: 0.2, z: 0.0, triangle: 0, flags: 0 }],
                grid: NvnmGrid { divisor: 1, grid_size_x: 1.0, grid_size_y: 1.0, bounds_max_x: 1.0, bounds_max_y: 1.0, cells: vec![NvnmGridCell { triangle_indices: vec![0] }], ..Default::default() },
            },
            vertex_flags: vec![1, 1, 1],
            cover_edges: vec![[1; 12]],
            trailer: STARFIELD_NVNM_TRAILER,
        }
    }

    #[test]
    fn starfield_nvnm_row_sizes_and_roundtrip() {
        let nvnm = sample();
        let bytes = write_starfield_nvnm(&nvnm);
        // header 16 + verts 4+3*16 + tris 4+21 + links 4 + doors 4+10 + cover 4+12 + map 4+4 + wps 4+18 + grid 4+32+4+2 + trailer 4
        assert_eq!(bytes.len(), 16 + 52 + 25 + 4 + 14 + 16 + 8 + 22 + 42 + 4);
        assert_eq!(&bytes[bytes.len() - 4..], &[12, 0, 8, 0]);
        assert_eq!(parse_starfield_nvnm(&bytes).unwrap(), nvnm);
        assert!(parse_starfield_nvnm(&bytes[..bytes.len() - 1]).is_err());
        assert!(super::super::parse_nvnm(&bytes).is_err(), "the FO4 parser must not accept v17");
    }
}
