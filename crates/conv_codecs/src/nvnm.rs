//! NVNM navmesh geometry. FO4 (v15) and FO76 share the geometry layout; FO76 also writes a zero-byte marker variant
//! (`conversion::fo76_navmesh` drops it). Starfield (v17) adds a u32 per cover row and, in records of form version
//! >= 493, a u32 per vertex (6 Starfield.esm navmeshes at form versions 436-476 have 12-byte vertices; none seen in
//! 477..493). Skyrim SE (v12) has its own older layout ([`SkyrimGeometry`]); FO3/FNV have no NVNM. Skyrim and Starfield
//! row layouts follow xEdit `wbNVNM`.

use crate::io::{Put, Reader};
use crate::{Codec, Game};

#[derive(Clone, Debug, PartialEq)]
pub enum Nvnm {
    Empty,
    Geometry(Box<Geometry>),
    Skyrim(Box<SkyrimGeometry>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    pub version: u32,
    pub flags: u32,
    /// WRLD FormID; 0 for an interior.
    pub parent_world: u32,
    /// Interior: parent CELL FormID. Exterior: grid y (low i16), grid x (high i16).
    pub parent_cell_or_grid: u32,
    pub vertices: Vec<[f32; 3]>,
    /// Starfield (form version >= 493): the unknown u32 after each vertex,
    /// parallel to `vertices`; written when non-empty.
    pub vertex_extra: Vec<u32>,
    pub triangles: Vec<Triangle>,
    pub edge_links: Vec<EdgeLink>,
    pub door_links: Vec<DoorLink>,
    pub cover_array: Vec<[u8; 8]>,
    /// Starfield: the extra u32 after each 8-byte cover row, parallel to
    /// `cover_array`; written when non-empty.
    pub cover_extra: Vec<u32>,
    /// (cover index, triangle index).
    pub cover_triangle_mappings: Vec<(u16, i16)>,
    pub waypoints: Vec<Waypoint>,
    /// Present when at least the 36-byte grid header follows the waypoints.
    pub grid: Option<Grid>,
    /// Bytes after the grid (or after the waypoints when there is no grid).
    pub trailing: Vec<u8>,
}

impl Geometry {
    pub fn grid_xy(&self) -> Option<(i16, i16)> {
        (self.parent_world != 0).then(|| {
            let v = self.parent_cell_or_grid;
            ((v >> 16) as u16 as i16, v as u16 as i16)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Triangle {
    pub vertices: [u16; 3],
    /// Neighbour triangle per edge; -1 = none.
    pub links: [i16; 3],
    /// Bytes 12..21 of the row; the triangle flags are `tail[5..7]`.
    pub tail: [u8; 9],
}

impl Triangle {
    pub fn flags(&self) -> u16 {
        u16::from_le_bytes([self.tail[5], self.tail[6]])
    }

    pub fn set_flags(&mut self, flags: u16) {
        self.tail[5..7].copy_from_slice(&flags.to_le_bytes());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeLink {
    pub kind: u32,
    pub navmesh: u32,
    pub triangle: i16,
    pub edge: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorLink {
    pub triangle: i16,
    pub padding: [u8; 4],
    pub door_ref: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Waypoint {
    pub position: [f32; 3],
    pub triangle: i16,
    pub flags: u32,
}

/// Skyrim SE v12 geometry: 16-byte triangles, 10-byte edge links, a cover
/// triangle list instead of cover rows/mappings, no waypoints.
#[derive(Clone, Debug, PartialEq)]
pub struct SkyrimGeometry {
    pub version: u32,
    /// CRC magic (0xA5E9A03C).
    pub magic: u32,
    pub parent_world: u32,
    pub parent_cell_or_grid: u32,
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<SkyrimTriangle>,
    pub edge_links: Vec<SkyrimEdgeLink>,
    pub door_links: Vec<DoorLink>,
    pub cover_triangles: Vec<i16>,
    pub grid: Option<Grid>,
    pub trailing: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkyrimTriangle {
    pub vertices: [u16; 3],
    /// Neighbour triangle per edge, or an edge-link index when the edge's
    /// flag bit (0..3) is set; -1 = none.
    pub links: [i16; 3],
    pub flags: u16,
    pub cover_flags: u16,
}

/// 10-byte Skyrim edge link (FO4 adds the edge index byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkyrimEdgeLink {
    pub kind: u32,
    pub navmesh: u32,
    pub triangle: i16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Grid {
    pub divisor: u32,
    /// grid size x/y, bounds min xyz, bounds max xyz.
    pub dims: [f32; 8],
    /// divisor² cells, row-major, each a list of triangle indices.
    pub cells: Vec<Vec<i16>>,
}

fn rows<'a, T>(
    r: &mut Reader<'a>,
    row: usize,
    read: impl Fn(&mut Reader<'a>) -> Option<T>,
) -> Option<Vec<T>> {
    let n = r.u32()? as usize;
    let n = r.count(n, row)?;
    (0..n).map(|_| read(r)).collect()
}

fn read_vec3(r: &mut Reader) -> Option<[f32; 3]> {
    Some([r.f32()?, r.f32()?, r.f32()?])
}

fn read_door_link(r: &mut Reader) -> Option<DoorLink> {
    Some(DoorLink {
        triangle: r.i16()?,
        padding: r.array()?,
        door_ref: r.u32()?,
    })
}

fn write_door_links(out: &mut Vec<u8>, door_links: &[DoorLink]) {
    (door_links.len() as u32).put(out);
    for d in door_links {
        d.triangle.put(out);
        d.padding.put(out);
        d.door_ref.put(out);
    }
}

fn read_grid_and_trailing(r: &mut Reader) -> Option<(Option<Grid>, Vec<u8>)> {
    let grid = if r.remaining() >= 36 {
        Some(read_grid(r)?)
    } else {
        None
    };
    Some((grid, r.rest().to_vec()))
}

fn write_grid_and_trailing(out: &mut Vec<u8>, grid: &Option<Grid>, trailing: &[u8]) {
    if let Some(grid) = grid {
        grid.divisor.put(out);
        grid.dims.iter().for_each(|v| v.put(out));
        for cell in &grid.cells {
            (cell.len() as u32).put(out);
            cell.iter().for_each(|t| t.put(out));
        }
    }
    out.extend_from_slice(trailing);
}

fn parse_skyrim(r: &mut Reader) -> Option<SkyrimGeometry> {
    let version = r.u32()?;
    let magic = r.u32()?;
    let parent_world = r.u32()?;
    let parent_cell_or_grid = r.u32()?;
    let vertices = rows(r, 12, read_vec3)?;
    let triangles = rows(r, 16, |r| {
        Some(SkyrimTriangle {
            vertices: [r.u16()?, r.u16()?, r.u16()?],
            links: [r.i16()?, r.i16()?, r.i16()?],
            flags: r.u16()?,
            cover_flags: r.u16()?,
        })
    })?;
    let edge_links = rows(r, 10, |r| {
        Some(SkyrimEdgeLink {
            kind: r.u32()?,
            navmesh: r.u32()?,
            triangle: r.i16()?,
        })
    })?;
    let door_links = rows(r, 10, read_door_link)?;
    let cover_triangles = rows(r, 2, Reader::i16)?;
    let (grid, trailing) = read_grid_and_trailing(r)?;
    Some(SkyrimGeometry {
        version,
        magic,
        parent_world,
        parent_cell_or_grid,
        vertices,
        triangles,
        edge_links,
        door_links,
        cover_triangles,
        grid,
        trailing,
    })
}

fn encode_skyrim(out: &mut Vec<u8>, g: &SkyrimGeometry) {
    g.version.put(out);
    g.magic.put(out);
    g.parent_world.put(out);
    g.parent_cell_or_grid.put(out);
    (g.vertices.len() as u32).put(out);
    g.vertices.iter().flatten().for_each(|v| v.put(out));
    (g.triangles.len() as u32).put(out);
    for t in &g.triangles {
        t.vertices.iter().for_each(|v| v.put(out));
        t.links.iter().for_each(|v| v.put(out));
        t.flags.put(out);
        t.cover_flags.put(out);
    }
    (g.edge_links.len() as u32).put(out);
    for e in &g.edge_links {
        e.kind.put(out);
        e.navmesh.put(out);
        e.triangle.put(out);
    }
    write_door_links(out, &g.door_links);
    (g.cover_triangles.len() as u32).put(out);
    g.cover_triangles.iter().for_each(|t| t.put(out));
    write_grid_and_trailing(out, &g.grid, &g.trailing);
}

fn read_grid(r: &mut Reader) -> Option<Grid> {
    let divisor = r.u32()?;
    let mut dims = [0f32; 8];
    for d in &mut dims {
        *d = r.f32()?;
    }
    let cell_count = (divisor as usize).checked_mul(divisor as usize)?;
    let mut cells = Vec::with_capacity(r.count(cell_count, 4)?);
    for _ in 0..cell_count {
        cells.push(rows(r, 2, Reader::i16)?);
    }
    Some(Grid {
        divisor,
        dims,
        cells,
    })
}

/// Lowest Starfield form version seen with the per-vertex u32.
pub const STARFIELD_VERTEX_EXTRA_FROM: u16 = 493;

impl Codec for Nvnm {
    /// Source game and the host record's form version.
    type Ctx = (Game, u16);

    fn parse(data: &[u8], (game, form_version): (Game, u16)) -> Option<Self> {
        if data.is_empty() {
            return Some(Self::Empty);
        }
        let mut r = Reader::new(data);
        match game {
            Game::SkyrimSe => return Some(Self::Skyrim(Box::new(parse_skyrim(&mut r)?))),
            Game::Fo3 | Game::Fnv => return None,
            _ => {}
        }
        let starfield = game == Game::Starfield;
        let vertex_extra_column = starfield && form_version >= STARFIELD_VERTEX_EXTRA_FROM;
        let version = r.u32()?;
        let flags = r.u32()?;
        let parent_world = r.u32()?;
        let parent_cell_or_grid = r.u32()?;
        let (vertices, vertex_extra) = if vertex_extra_column {
            rows(&mut r, 16, |r| Some((read_vec3(r)?, r.u32()?)))?
                .into_iter()
                .unzip()
        } else {
            (rows(&mut r, 12, read_vec3)?, Vec::new())
        };
        let triangles = rows(&mut r, 21, |r| {
            Some(Triangle {
                vertices: [r.u16()?, r.u16()?, r.u16()?],
                links: [r.i16()?, r.i16()?, r.i16()?],
                tail: r.array()?,
            })
        })?;
        let edge_links = rows(&mut r, 11, |r| {
            Some(EdgeLink {
                kind: r.u32()?,
                navmesh: r.u32()?,
                triangle: r.i16()?,
                edge: r.u8()?,
            })
        })?;
        let door_links = rows(&mut r, 10, read_door_link)?;
        let (cover_array, cover_extra) = if starfield {
            rows(&mut r, 12, |r| Some((r.array::<8>()?, r.u32()?)))?
                .into_iter()
                .unzip()
        } else {
            (rows(&mut r, 8, Reader::array::<8>)?, Vec::new())
        };
        let cover_triangle_mappings = rows(&mut r, 4, |r| Some((r.u16()?, r.i16()?)))?;
        let waypoints = rows(&mut r, 18, |r| {
            Some(Waypoint {
                position: [r.f32()?, r.f32()?, r.f32()?],
                triangle: r.i16()?,
                flags: r.u32()?,
            })
        })?;
        let (grid, trailing) = read_grid_and_trailing(&mut r)?;
        Some(Self::Geometry(Box::new(Geometry {
            version,
            flags,
            parent_world,
            parent_cell_or_grid,
            vertices,
            vertex_extra,
            triangles,
            edge_links,
            door_links,
            cover_array,
            cover_extra,
            cover_triangle_mappings,
            waypoints,
            grid,
            trailing,
        })))
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        let g = match self {
            Self::Empty => return,
            Self::Skyrim(g) => return encode_skyrim(out, g),
            Self::Geometry(g) => g,
        };
        g.version.put(out);
        g.flags.put(out);
        g.parent_world.put(out);
        g.parent_cell_or_grid.put(out);
        (g.vertices.len() as u32).put(out);
        for (i, v) in g.vertices.iter().enumerate() {
            v.iter().for_each(|c| c.put(out));
            if !g.vertex_extra.is_empty() {
                g.vertex_extra.get(i).copied().unwrap_or(0).put(out);
            }
        }
        (g.triangles.len() as u32).put(out);
        for t in &g.triangles {
            t.vertices.iter().for_each(|v| v.put(out));
            t.links.iter().for_each(|v| v.put(out));
            t.tail.put(out);
        }
        (g.edge_links.len() as u32).put(out);
        for e in &g.edge_links {
            e.kind.put(out);
            e.navmesh.put(out);
            e.triangle.put(out);
            e.edge.put(out);
        }
        write_door_links(out, &g.door_links);
        (g.cover_array.len() as u32).put(out);
        for (i, c) in g.cover_array.iter().enumerate() {
            c.put(out);
            if !g.cover_extra.is_empty() {
                g.cover_extra.get(i).copied().unwrap_or(0).put(out);
            }
        }
        (g.cover_triangle_mappings.len() as u32).put(out);
        for (c, t) in &g.cover_triangle_mappings {
            c.put(out);
            t.put(out);
        }
        (g.waypoints.len() as u32).put(out);
        for w in &g.waypoints {
            w.position.iter().for_each(|v| v.put(out));
            w.triangle.put(out);
            w.flags.put(out);
        }
        write_grid_and_trailing(out, &g.grid, &g.trailing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RoundTrip, round_trip};

    #[test]
    fn geometry_round_trip_with_grid() {
        let mut b = Vec::new();
        for v in [15u32, 0, 0x0000_003C, 0xFFFE_0003] {
            v.put(&mut b);
        }
        3u32.put(&mut b);
        for v in [0f32, 0., 0., 100., 0., 0., 0., 100., 0.] {
            v.put(&mut b);
        }
        1u32.put(&mut b);
        for v in [0u16, 1, 2] {
            v.put(&mut b);
        }
        for v in [-1i16, 0, -1] {
            v.put(&mut b);
        }
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0x01, 0, 0, 0]);
        1u32.put(&mut b);
        b.extend_from_slice(&[0, 0, 0, 0, 0x34, 0x12, 0, 0, 0, 0, 1]);
        0u32.put(&mut b);
        0u32.put(&mut b);
        0u32.put(&mut b);
        0u32.put(&mut b);
        1u32.put(&mut b);
        for v in [0f32; 8] {
            v.put(&mut b);
        }
        1u32.put(&mut b);
        0i16.put(&mut b);
        assert_eq!(round_trip::<Nvnm>(&b, (Game::Fo4, 131)), RoundTrip::Exact);
        let Nvnm::Geometry(g) = Nvnm::parse(&b, (Game::Fo4, 131)).unwrap() else {
            panic!()
        };
        assert_eq!(g.grid_xy(), Some((-2, 3)));
        assert_eq!(g.triangles[0].flags(), 1);
        assert_eq!(g.edge_links[0].navmesh, 0x1234);
        assert_eq!(g.grid.unwrap().cells, vec![vec![0]]);
        assert_eq!(round_trip::<Nvnm>(&[], (Game::Fo76, 0)), RoundTrip::Exact);
    }

    /// Shape of Skyrim Update.esm NAVM 0100310C: one triangle, one cover
    /// triangle, a 1x1 grid and no edge or door links.
    #[test]
    fn skyrim_geometry_round_trip() {
        let mut b = Vec::new();
        for v in [12u32, 0xA5E9_A03C, 0, 0x0100_30E8, 3] {
            v.put(&mut b);
        }
        for v in [0f32, 0., 0., 100., 0., 0., 0., 100., 0.] {
            v.put(&mut b);
        }
        1u32.put(&mut b);
        for v in [0i16, 1, 2, -1, 0, -1] {
            v.put(&mut b);
        }
        0x0800u16.put(&mut b);
        0x400Fu16.put(&mut b);
        0u32.put(&mut b);
        0u32.put(&mut b);
        1u32.put(&mut b);
        0i16.put(&mut b);
        1u32.put(&mut b);
        for v in [448f32, 448., 0., 0., 0., 100., 100., 0.] {
            v.put(&mut b);
        }
        1u32.put(&mut b);
        0i16.put(&mut b);
        assert_eq!(
            round_trip::<Nvnm>(&b, (Game::SkyrimSe, 44)),
            RoundTrip::Exact
        );
        let Nvnm::Skyrim(g) = Nvnm::parse(&b, (Game::SkyrimSe, 44)).unwrap() else {
            panic!()
        };
        assert_eq!(g.triangles[0].cover_flags, 0x400F);
        assert_eq!(g.cover_triangles, vec![0]);
        assert_eq!(g.grid.unwrap().cells, vec![vec![0]]);
    }

    #[test]
    fn starfield_vertex_and_cover_columns() {
        let mut b = Vec::new();
        for v in [17u32, 0xA5E9_A03C, 0, 0x0000_1234, 1] {
            v.put(&mut b);
        }
        for v in [1f32, 2., 3.] {
            v.put(&mut b);
        }
        1u32.put(&mut b);
        for v in [0u32, 0, 0, 1] {
            v.put(&mut b);
        }
        b.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        9u32.put(&mut b);
        for v in [0u32, 0] {
            v.put(&mut b);
        }
        b.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            round_trip::<Nvnm>(&b, (Game::Starfield, 581)),
            RoundTrip::Exact
        );
        let Nvnm::Geometry(g) = Nvnm::parse(&b, (Game::Starfield, 581)).unwrap() else {
            panic!()
        };
        assert_eq!(g.vertex_extra, vec![1]);
        assert_eq!(g.cover_extra, vec![9]);
        assert_eq!(g.trailing, vec![0; 4]);
        // Older Starfield records: 12-byte vertices, so the column is gone.
        let mut old = b.clone();
        old.drain(32..36);
        let Nvnm::Geometry(g) = Nvnm::parse(&old, (Game::Starfield, 476)).unwrap() else {
            panic!()
        };
        assert!(g.vertex_extra.is_empty());
        assert_eq!(
            round_trip::<Nvnm>(&old, (Game::Starfield, 476)),
            RoundTrip::Exact
        );
    }
}
