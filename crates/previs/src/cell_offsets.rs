//! FO4 WRLD OFST/CLSZ cell seek tables, rebuilt while `metadata` streams the stamped plugin so they describe
//! its final layout.
//!
//! The bytes match `esp_authoring_core::rebuild_worldspace_cell_offsets` followed by a ConversionRun
//! `save_target`: the grid is NAM0/NAM9 / 4096, indexed y-major; OFST holds each CELL header's offset from the
//! WRLD record header and CLSZ the CELL record plus its cell-children group plus 24. Only CELLs directly under
//! exterior sub-blocks are indexed, the last of duplicate coordinates wins. A rebuilt WRLD is written
//! uncompressed with both tables appended last. A world without exterior blocks only sheds stale tables, and
//! only when stored uncompressed (the esp loader keeps compressed records as raw payloads).

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::metadata::encode_subrecord;
use crate::plugin::{COMPRESSED_FLAG, HEADER_SIZE, Plugin, RecordRef, SubrecordIter};

pub(crate) const WORLD_TOP_GROUP_LABEL: u32 = u32::from_le_bytes(*b"WRLD");
pub(crate) const EXTERIOR_CELL_SUB_BLOCK: u32 = 5;
const WORLD_CHILDREN_GROUP: u32 = 1;
const EXTERIOR_CELL_BLOCK: u32 = 4;
const TABLES: [[u8; 4]; 2] = [*b"OFST", *b"CLSZ"];
const CLSZ_TRAILING_PAD: u64 = 24;
const CELL_GRID_UNITS: f32 = 4096.0;
const MAX_GRID_ENTRIES: u64 = 4096 * 4096;

#[derive(Debug, Default, Serialize)]
pub struct CellOffsetsReport {
    pub worldspaces_rebuilt: u32,
    pub cells_indexed: u64,
    pub cells_out_of_rect: u64,
    pub cells_missing_xclc: u64,
    pub duplicate_grid_cells: u64,
    pub warnings: Vec<String>,
}

/// An exterior sub-block CELL in the stamped layout: `offset` is from the WRLD
/// record header, `size` its record plus its cell-children group.
pub(crate) struct IndexedCell {
    pub xy: Option<(i64, i64)>,
    pub offset: u64,
    pub size: u64,
}

struct Grid {
    min_x: i64,
    min_y: i64,
    width: i64,
    height: i64,
}

impl Grid {
    fn entries(&self) -> u64 {
        (self.width * self.height) as u64
    }

    fn index_of(&self, x: i64, y: i64) -> Option<usize> {
        if x < self.min_x || y < self.min_y || x >= self.min_x + self.width || y >= self.min_y + self.height {
            return None;
        }
        Some(((y - self.min_y) * self.width + (x - self.min_x)) as usize)
    }
}

struct PendingWorld {
    header: [u8; HEADER_SIZE],
    body: Vec<u8>,
    grid: Grid,
}

impl PendingWorld {
    fn table_len(&self) -> usize {
        self.grid.entries() as usize * 4
    }

    fn len(&self) -> u64 {
        let framed = self.table_len() + if self.table_len() > 0xFFFF { 16 } else { 6 };
        (HEADER_SIZE + self.body.len() + 2 * framed) as u64
    }
}

#[derive(Default)]
pub(crate) struct CellOffsets {
    pub report: CellOffsetsReport,
    pub records: FxHashMap<usize, Vec<u8>>,
    pending: FxHashMap<usize, PendingWorld>,
    /// World-children GRUP source offset to its WRLD record's source offset.
    children: FxHashMap<usize, usize>,
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

impl CellOffsets {
    /// Plans every WRLD of a WRLD top group whose body is `start..end`: a WRLD
    /// record pairs with the world-children group right after it.
    pub fn plan_top_group(&mut self, plugin: &Plugin, start: usize, end: usize) {
        let data = plugin.bytes();
        let mut last_world: Option<(usize, u32)> = None;
        let mut cursor = start;
        while cursor < end {
            let size = u32_at(data, cursor + 4) as usize;
            if &data[cursor..cursor + 4] == b"GRUP" {
                if u32_at(data, cursor + 12) == WORLD_CHILDREN_GROUP
                    && let Some((world, form_id)) = last_world.take()
                    && u32_at(data, cursor + 8) == form_id
                {
                    self.plan_world(plugin, world, cursor);
                }
                cursor += size;
            } else {
                if &data[cursor..cursor + 4] == b"WRLD" {
                    last_world = Some((cursor, u32_at(data, cursor + 12)));
                }
                cursor += HEADER_SIZE + size;
            }
        }
    }

    fn plan_world(&mut self, plugin: &Plugin, world: usize, children: usize) {
        let data = plugin.bytes();
        let header: [u8; HEADER_SIZE] = data[world..world + HEADER_SIZE].try_into().unwrap();
        let flags = u32_at(&header, 8);
        let form_id = u32_at(&header, 12);
        let mut blocks = false;
        let (mut cursor, end) = (children + HEADER_SIZE, children + u32_at(data, children + 4) as usize);
        while cursor < end && !blocks {
            let grup = &data[cursor..cursor + 4] == b"GRUP";
            blocks = grup && u32_at(data, cursor + 12) == EXTERIOR_CELL_BLOCK;
            cursor += u32_at(data, cursor + 4) as usize + if grup { 0 } else { HEADER_SIZE };
        }
        if !blocks {
            let payload = &data[world + HEADER_SIZE..world + HEADER_SIZE + u32_at(&header, 4) as usize];
            if flags & COMPRESSED_FLAG == 0 && SubrecordIter::new(payload).any(|(signature, _)| TABLES.contains(&signature)) {
                self.records.insert(world, encode_record(header, &encode_without_tables(payload)));
            }
            return;
        }
        let reference = RecordRef { signature: *b"WRLD", offset: world, form_id, flags };
        let decoded = match plugin.subrecords_at(&reference) {
            Ok(decoded) => decoded,
            Err(error) => {
                self.report.warnings.push(format!("skipped OFST rebuild for '{form_id:08X}': {error}"));
                return;
            }
        };
        let grid = match grid_from_nam_bounds(decoded.raw()) {
            Ok(grid) => grid,
            Err(reason) => {
                let editor_id = decoded.first(b"EDID").map_or_else(
                    || format!("{form_id:08X}"),
                    |edid| String::from_utf8_lossy(&edid[..edid.iter().position(|&b| b == 0).unwrap_or(edid.len())]).into_owned(),
                );
                self.report.warnings.push(format!("skipped OFST rebuild for '{editor_id}': {reason}"));
                return;
            }
        };
        let mut header = header;
        header[8..12].copy_from_slice(&(flags & !COMPRESSED_FLAG).to_le_bytes());
        self.pending.insert(world, PendingWorld { header, body: encode_without_tables(decoded.raw()), grid });
        self.children.insert(children, world);
    }

    pub fn record_len(&self, offset: usize) -> Option<u64> {
        self.records
            .get(&offset)
            .map(|bytes| bytes.len() as u64)
            .or_else(|| self.pending.get(&offset).map(PendingWorld::len))
    }

    /// For the world-children group at `offset` whose tables are rebuilt: its
    /// WRLD record's offset and stamped length.
    pub fn take_children(&mut self, offset: usize) -> Option<(usize, u64)> {
        let world = self.children.remove(&offset)?;
        Some((world, self.pending[&world].len()))
    }

    pub fn finish_world(&mut self, world: usize, cells: &[IndexedCell]) {
        let pending = self.pending.remove(&world).expect("planned world");
        let mut ofst = vec![0u8; pending.table_len()];
        let mut clsz = vec![0u8; pending.table_len()];
        for cell in cells {
            let Some((x, y)) = cell.xy else {
                self.report.cells_missing_xclc += 1;
                continue;
            };
            let Some(index) = pending.grid.index_of(x, y) else {
                self.report.cells_out_of_rect += 1;
                continue;
            };
            let (Ok(offset), Ok(size)) = (u32::try_from(cell.offset), u32::try_from(cell.size + CLSZ_TRAILING_PAD)) else {
                self.report.warnings.push(format!("cell ({x},{y}) exceeds u32 offset range; entry left empty"));
                continue;
            };
            let at = index * 4;
            if ofst[at..at + 4] != [0; 4] {
                self.report.duplicate_grid_cells += 1;
            }
            ofst[at..at + 4].copy_from_slice(&offset.to_le_bytes());
            clsz[at..at + 4].copy_from_slice(&size.to_le_bytes());
            self.report.cells_indexed += 1;
        }
        let planned = pending.len();
        let mut body = pending.body;
        encode_subrecord(&mut body, b"OFST", &ofst);
        encode_subrecord(&mut body, b"CLSZ", &clsz);
        let record = encode_record(pending.header, &body);
        debug_assert_eq!(record.len() as u64, planned, "the stamped layout was planned with this WRLD length");
        self.records.insert(world, record);
        self.report.worldspaces_rebuilt += 1;
    }
}

pub(crate) fn cell_grid_coords(subrecords: &[u8]) -> Option<(i64, i64)> {
    let (_, xclc) = SubrecordIter::new(subrecords).find(|(signature, _)| signature == b"XCLC")?;
    let coordinate = |at: usize| i32::from_le_bytes(xclc[at..at + 4].try_into().unwrap()) as i64;
    (xclc.len() >= 8).then(|| (coordinate(0), coordinate(4)))
}

pub(crate) fn encode_without_tables(subrecords: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(subrecords.len());
    for (signature, data) in SubrecordIter::new(subrecords).filter(|(signature, _)| !TABLES.contains(signature)) {
        encode_subrecord(&mut body, &signature, data);
    }
    body
}

fn encode_record(mut header: [u8; HEADER_SIZE], body: &[u8]) -> Vec<u8> {
    header[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    let mut record = Vec::with_capacity(HEADER_SIZE + body.len());
    record.extend_from_slice(&header);
    record.extend_from_slice(body);
    record
}

fn grid_from_nam_bounds(subrecords: &[u8]) -> Result<Grid, String> {
    let bounds = |signature: &[u8; 4]| -> Result<(f32, f32), String> {
        let name = String::from_utf8_lossy(signature);
        let (_, data) = SubrecordIter::new(subrecords)
            .find(|(found, _)| found == signature)
            .ok_or_else(|| format!("missing {name}"))?;
        if data.len() < 8 {
            return Err(format!("{name} shorter than 8 bytes"));
        }
        Ok((f32::from_le_bytes(data[0..4].try_into().unwrap()), f32::from_le_bytes(data[4..8].try_into().unwrap())))
    };
    let (min_wx, min_wy) = bounds(b"NAM0")?;
    let (max_wx, max_wy) = bounds(b"NAM9")?;
    let cell = |v: f32, label: &str| -> Result<i64, String> {
        let c = v / CELL_GRID_UNITS;
        if !c.is_finite() || c.fract() != 0.0 {
            return Err(format!("{label} {v} is not cell-aligned; engine grid derivation unverified for unaligned bounds"));
        }
        Ok(c as i64)
    };
    let min_x = cell(min_wx, "NAM0.x")?;
    let min_y = cell(min_wy, "NAM0.y")?;
    let max_x = cell(max_wx, "NAM9.x")?;
    let max_y = cell(max_wy, "NAM9.y")?;
    if [min_x, min_y, max_x, max_y].iter().any(|c| c.unsigned_abs() > 1_000_000) {
        return Err(format!("implausible cell bounds ({min_x},{min_y})..({max_x},{max_y})"));
    }
    if max_x < min_x || max_y < min_y {
        return Err(format!("inverted bounds: ({min_x},{min_y})..({max_x},{max_y})"));
    }
    let grid = Grid { min_x, min_y, width: max_x - min_x + 1, height: max_y - min_y + 1 };
    if grid.entries() == 0 || grid.entries() > MAX_GRID_ENTRIES {
        return Err(format!("implausible grid {}x{}", grid.width, grid.height));
    }
    Ok(grid)
}
