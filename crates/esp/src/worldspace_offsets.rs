use crate::error::{EspError, EspResult};
use super::*;
use serde::Serialize;

// FO4 WRLD OFST/CLSZ cell seek tables (TESWorldSpace::offsetDataMap). Conversion strips the FO76 source tables (they
// encode source-file offsets); this rebuilds FO4-native ones against the target plugin's own layout. The format was
// decoded from Fallout4.esm and every DLC ESM; all 18 OFST-bearing vanilla worldspaces verify entry-exact:
//
// - Grid rect: NAM0/NAM9 world coords / 4096. Every vanilla (and converted)
//   worldspace is cell-aligned; an unaligned NAM pair means the engine's
//   rounding is unverifiable, so that worldspace is skipped with a warning
//   (wrong dimensions would make the engine seek to wrong bytes, which is worse than shipping no table).
// - Index: y-major, `idx = (y - min_y) * width + (x - min_x)`; 0 = no cell.
// - OFST[idx]: u32 byte offset of the CELL record header relative to the WRLD
//   record header in the serialized file.
// - CLSZ[idx]: CELL record size + its cell-children group size + 24. Vanilla
//   mixes the +24 form (base-game Commonwealth: all 36864 cells) with the
//   exact form (DLCs, partially), so the engine tolerates both; we match the
//   base game.
// - Only CELLs under exterior sub-block groups are indexed. The worldspace
//   persistent cell also carries XCLC (0,0) but sits directly under the world
//   children group and is excluded; the wilderness (0,0) cell wins.
// - The tables are the last two WRLD subrecords (OFST then CLSZ) and exceed
//   64 KiB on large worlds; XXXX framing is applied by the serializer.
//
// Offsets encode the final byte layout, so this must be the last mutation before the plugin is written. The
// measure-walk below sizes every item with the serializer's own framing functions, so measure and save agree
// structurally (compressed records re-emit their raw payload verbatim).

const CLSZ_TRAILING_PAD: u64 = 24;
const CELL_GRID_UNITS: f32 = 4096.0;
const MAX_GRID_ENTRIES: u64 = 4096 * 4096;

#[derive(Default, Serialize)]
pub struct WorldspaceCellOffsetsPayload {
    pub worldspaces_rebuilt: u32,
    pub cells_indexed: u64,
    pub cells_out_of_rect: u64,
    pub cells_missing_xclc: u64,
    pub duplicate_grid_cells: u64,
    pub warnings: Vec<String>,
}

pub(super) struct Grid {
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
        if x < self.min_x
            || y < self.min_y
            || x >= self.min_x + self.width
            || y >= self.min_y + self.height
        {
            return None;
        }
        Some(((y - self.min_y) * self.width + (x - self.min_x)) as usize)
    }
}

struct CellEntry {
    xy: Option<(i64, i64)>,
    rel_offset: u64,
    cell_size: u64,
}

#[derive(Default)]
pub(super) struct AuthoringOffsets {
    pub(super) exterior_count: Option<usize>,
    worlds: HashMap<u32, StreamedWorld>,
    active: Option<(u32, u64)>,
    subblock: Option<u64>,
    cell_children: Option<u64>,
}

struct StreamedWorld {
    record: ParsedRecord,
    grid: Grid,
    start: u64,
    len: u64,
    cells: Vec<CellEntry>,
}

impl AuthoringOffsets {
    fn index_grid(&self, subs: &[ParsedSubrecord]) -> Option<Grid> {
        let grid = grid_from_nam_bounds(subs).ok()?;
        let mut offsets = subs.iter().filter(|s| s.signature == "OFST");
        let mut sizes = subs.iter().filter(|s| s.signature == "CLSZ");
        let ofst = &offsets.next()?.data;
        if ofst.len() != grid.entries() as usize * 4
            || sizes.next().is_some_and(|s| s.data.len() != ofst.len())
            || offsets.next().is_some()
            || sizes.next().is_some()
        {
            return None;
        }
        // The master's index cannot describe an override with fewer exterior cells.
        if let Some(count) = self.exterior_count {
            if count == 0
                || ofst
                    .chunks_exact(4)
                    .filter(|v| *v != [0; 4])
                    .nth(count)
                    .is_some()
            {
                return None;
            }
        }
        Some(grid)
    }

    pub(super) fn prepare(
        &mut self,
        record: &ParsedRecord,
        start: u64,
    ) -> EspResult<Option<ParsedRecord>> {
        let mut record = record.clone();
        if record.subrecords.is_empty() {
            record.subrecords = materialized_subrecords(&record).map_err(EspError::value)?;
        }
        if !record
            .subrecords
            .iter()
            .any(|s| matches!(s.signature.as_str(), "OFST" | "CLSZ"))
        {
            return Ok(None);
        }
        let Some(grid) = self.index_grid(&record.subrecords) else {
            strip_tables(&mut record);
            return Ok(Some(record));
        };
        let len = serialized_record_len(&record, MODERN_HEADER_SIZE)?;
        self.worlds.insert(
            record.form_id,
            StreamedWorld {
                record,
                grid,
                start,
                len,
                cells: Vec::new(),
            },
        );
        Ok(None)
    }

    pub(super) fn begin_group(&mut self, label: [u8; 4], group_type: i32, start: u64) {
        match group_type {
            1 => self.active = Some((u32::from_le_bytes(label), start)),
            EXTERIOR_CELL_SUBBLOCK => self.subblock = Some(start),
            CELL_CHILD_GROUP if self.subblock.is_some() => self.cell_children = Some(start),
            _ => {}
        }
    }

    fn world(&mut self) -> Option<&mut StreamedWorld> {
        self.worlds.get_mut(&self.active?.0)
    }

    pub(super) fn cell(&mut self, record: &ParsedRecord, start: u64, len: u64) {
        if self.subblock.is_some() {
            if let Some(world) = self.world() {
                world.cells.push(CellEntry {
                    xy: cell_grid_coords(record),
                    rel_offset: start - world.start,
                    cell_size: len + CLSZ_TRAILING_PAD,
                });
            }
        }
    }

    pub(super) fn end_group(&mut self, start: u64, size: u32) {
        if self.active.is_some_and(|(_, pos)| pos == start) {
            self.active = None;
        } else if self.subblock == Some(start) {
            self.subblock = None;
        } else if self.cell_children == Some(start) {
            self.cell_children = None;
            if let Some(world) = self.world()
                && let Some(cell) = world.cells.last_mut()
                && world.start + cell.rel_offset + cell.cell_size - CLSZ_TRAILING_PAD == start
            {
                cell.cell_size += u64::from(size);
            }
        }
    }

    pub(super) fn patch(self, file: &mut File) -> EspResult<()> {
        for (form_id, mut world) in self.worlds {
            let mut report = WorldspaceCellOffsetsPayload::default();
            let (ofst, mut clsz) = fill_tables(&world.grid, &world.cells, &mut report);
            let invalid = |reason: &str| {
                EspError::value(format!(
                    "WRLD {form_id:08X} {reason}. Remove Offsets and CellSizes from the authoring record."
                ))
            };
            if world.cells.is_empty()
                || report.cells_indexed != world.cells.len() as u64
                || report.duplicate_grid_cells != 0
            {
                return Err(invalid("cannot index exterior cells"));
            }
            let mut stale = false;
            for field in &world.record.subrecords {
                match field.signature.as_str() {
                    "OFST" => stale |= field.data[..] != ofst,
                    "CLSZ" => {
                        // Vanilla DLCs also use exact cell lengths without the trailing pad.
                        for (actual, expected) in
                            field.data.chunks_exact(4).zip(clsz.chunks_exact_mut(4))
                        {
                            let size = u32::from_le_bytes(actual.try_into().unwrap()) as u64;
                            let padded =
                                u32::from_le_bytes(expected[..].try_into().unwrap()) as u64;
                            if size + CLSZ_TRAILING_PAD == padded {
                                expected.copy_from_slice(actual);
                            }
                        }
                        stale |= field.data[..] != clsz;
                    }
                    _ => {}
                }
            }
            if !stale {
                continue;
            }
            world.record.raw_payload = None;
            replace_tables(&mut world.record, ofst, clsz);
            let bytes = record_bytes_from_parsed(&world.record, MODERN_HEADER_SIZE)?;
            if bytes.len() as u64 != world.len {
                return Err(invalid(
                    "would change length when refreshing compressed cell tables",
                ));
            }
            file.seek(SeekFrom::Start(world.start))
                .and_then(|_| file.write_all(&bytes))
                .map_err(|err| EspError::io(format!("patch WRLD cell tables: {err}")))?;
        }
        Ok(())
    }
}

pub fn rebuild_worldspace_cell_offsets(
    plugin: &mut ParsedPlugin,
) -> EspResult<WorldspaceCellOffsetsPayload> {
    let mut payload = WorldspaceCellOffsetsPayload::default();
    let header_size = plugin.header_size;
    if header_size != MODERN_HEADER_SIZE {
        payload.warnings.push(format!(
            "skipped OFST rebuild: legacy header size {header_size} is not the FO4 record layout"
        ));
        return Ok(payload);
    }

    for item in &mut plugin.root_items {
        let ParsedItem::Group(group) = item else {
            continue;
        };
        if group.group_type != 0 || group.label != *b"WRLD" {
            continue;
        }
        rebuild_top_group(group, header_size, &mut payload)?;
    }
    Ok(payload)
}

/// Run by every save. A conversion pass after `rebuild_cell_offsets` that resizes or removes a record inside a world
/// (e.g. the save's null-slot gate deleting placed refs) leaves OFST seeking into the wrong bytes and FO4 loads no
/// exterior cells. Only worlds whose OFST no longer matches the layout are rebuilt, so an untouched plugin (vanilla
/// DLC CLSZ included) saves byte-exact.
pub(crate) fn refresh_stale_worldspace_cell_offsets(plugin: &mut ParsedPlugin) -> EspResult<u32> {
    let header_size = plugin.header_size;
    if header_size != MODERN_HEADER_SIZE {
        return Ok(0);
    }
    let mut payload = WorldspaceCellOffsetsPayload::default();
    for item in &mut plugin.root_items {
        let ParsedItem::Group(top) = item else {
            continue;
        };
        if top.group_type != 0 || top.label != *b"WRLD" {
            continue;
        }
        for (wrld_idx, children_idx) in world_pairs(top) {
            if stored_ofst_is_stale(top, wrld_idx, children_idx, header_size)? {
                rebuild_worldspace(top, wrld_idx, children_idx, header_size, &mut payload)?;
            }
        }
    }
    Ok(payload.worldspaces_rebuilt)
}

fn stored_ofst_is_stale(
    top: &ParsedGroup,
    wrld_idx: usize,
    children_idx: usize,
    header_size: usize,
) -> EspResult<bool> {
    let ParsedItem::Record(record) = &top.children[wrld_idx] else {
        return Ok(false);
    };
    let Ok(subrecords) = materialized_subrecords(record) else {
        return Ok(false);
    };
    let Some(stored) = subrecords.iter().find(|s| s.signature.as_str() == "OFST") else {
        return Ok(false);
    };
    // The rebuild would skip this world too.
    let Ok(grid) = grid_from_nam_bounds(&subrecords) else {
        return Ok(false);
    };
    if stored.data.len() != grid.entries() as usize * 4 {
        return Ok(true);
    }
    let mut cells = Vec::new();
    let mut cursor = serialized_record_len(record, header_size)?;
    if let ParsedItem::Group(group) = &top.children[children_idx] {
        measure_group(group, header_size, &mut cursor, &mut cells, &mut serialized_record_len)?;
    }
    let (ofst, _) = fill_tables(&grid, &cells, &mut WorldspaceCellOffsetsPayload::default());
    Ok(ofst[..] != stored.data[..])
}

/// (WRLD record index, world-children group index) pairs.
pub(super) fn world_pairs(top: &ParsedGroup) -> Vec<(usize, usize)> {
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut last_wrld: Option<(usize, u32)> = None;
    for (idx, child) in top.children.iter().enumerate() {
        match child {
            ParsedItem::Record(record) if record.signature.as_str() == "WRLD" => {
                last_wrld = Some((idx, record.form_id));
            }
            ParsedItem::Group(group) if group.group_type == 1 => {
                if let Some((wrld_idx, form_id)) = last_wrld {
                    if group.label == form_id.to_le_bytes() {
                        pairs.push((wrld_idx, idx));
                    }
                }
                last_wrld = None;
            }
            _ => {}
        }
    }
    pairs
}

fn rebuild_top_group(
    top: &mut ParsedGroup,
    header_size: usize,
    payload: &mut WorldspaceCellOffsetsPayload,
) -> EspResult<()> {
    for (wrld_idx, children_idx) in world_pairs(top) {
        rebuild_worldspace(top, wrld_idx, children_idx, header_size, payload)?;
    }
    Ok(())
}

fn rebuild_worldspace(
    top: &mut ParsedGroup,
    wrld_idx: usize,
    children_idx: usize,
    header_size: usize,
    payload: &mut WorldspaceCellOffsetsPayload,
) -> EspResult<()> {
    if let Some(grid) = prepare_worldspace(top, wrld_idx, children_idx, payload) {
        populate_worldspace_tables(top, wrld_idx, children_idx, header_size, grid, payload, serialized_record_len)?;
    }
    Ok(())
}

pub(super) fn prepare_worldspace(
    top: &mut ParsedGroup,
    wrld_idx: usize,
    children_idx: usize,
    payload: &mut WorldspaceCellOffsetsPayload,
) -> Option<Grid> {
    let has_blocks = match &top.children[children_idx] {
        ParsedItem::Group(group) => group
            .children
            .iter()
            .any(|c| matches!(c, ParsedItem::Group(g) if g.group_type == EXTERIOR_CELL_BLOCK)),
        _ => false,
    };

    let ParsedItem::Record(record) = &mut top.children[wrld_idx] else {
        return None;
    };
    if !has_blocks {
        strip_tables(record);
        return None;
    }
    match prepare_wrld_record(record) {
        Ok(grid) => Some(grid),
        Err(reason) => {
            let editor_id = record_editor_id(record);
            payload.warnings.push(format!("skipped OFST rebuild for '{editor_id}': {reason}"));
            None
        }
    }
}

pub(super) fn populate_worldspace_tables(
    top: &mut ParsedGroup,
    wrld_idx: usize,
    children_idx: usize,
    header_size: usize,
    grid: Grid,
    payload: &mut WorldspaceCellOffsetsPayload,
    mut record_len: impl FnMut(&ParsedRecord, usize) -> EspResult<u64>,
) -> EspResult<()> {
    let wrld_len = match &top.children[wrld_idx] {
        ParsedItem::Record(record) => serialized_record_len(record, header_size)?,
        _ => unreachable!(),
    };

    let mut cells: Vec<CellEntry> = Vec::new();
    let mut cursor = wrld_len;
    if let ParsedItem::Group(group) = &top.children[children_idx] {
        measure_group(group, header_size, &mut cursor, &mut cells, &mut record_len)?;
    }

    let (ofst, clsz) = fill_tables(&grid, &cells, payload);

    let ParsedItem::Record(record) = &mut top.children[wrld_idx] else {
        return Ok(());
    };
    replace_tables(record, ofst, clsz);
    payload.worldspaces_rebuilt += 1;
    Ok(())
}

fn replace_tables(record: &mut ParsedRecord, mut ofst: Vec<u8>, mut clsz: Vec<u8>) {
    for subrecord in record.subrecords.iter_mut().rev() {
        match subrecord.signature.as_str() {
            "OFST" => subrecord.data = Bytes::from(std::mem::take(&mut ofst)),
            "CLSZ" => subrecord.data = Bytes::from(std::mem::take(&mut clsz)),
            _ => {}
        }
    }
}

fn fill_tables(
    grid: &Grid,
    cells: &[CellEntry],
    payload: &mut WorldspaceCellOffsetsPayload,
) -> (Vec<u8>, Vec<u8>) {
    let entries = grid.entries() as usize;
    let mut ofst = vec![0u8; entries * 4];
    let mut clsz = vec![0u8; entries * 4];
    for cell in cells {
        let Some((x, y)) = cell.xy else {
            payload.cells_missing_xclc += 1;
            continue;
        };
        let Some(idx) = grid.index_of(x, y) else {
            payload.cells_out_of_rect += 1;
            continue;
        };
        if cell.rel_offset > u32::MAX as u64 || cell.cell_size > u32::MAX as u64 {
            payload.warnings.push(format!(
                "cell ({x},{y}) exceeds u32 offset range; entry left empty"
            ));
            continue;
        }
        let at = idx * 4;
        if ofst[at..at + 4] != [0, 0, 0, 0] {
            payload.duplicate_grid_cells += 1;
        }
        ofst[at..at + 4].copy_from_slice(&(cell.rel_offset as u32).to_le_bytes());
        clsz[at..at + 4].copy_from_slice(&(cell.cell_size as u32).to_le_bytes());
        payload.cells_indexed += 1;
    }
    (ofst, clsz)
}

/// Materialize the WRLD record's subrecords (it may be compressed or lazy),
/// drop any stale tables, and append zero-filled OFST/CLSZ placeholders of
/// their exact final size so the measure pass sees the final record length.
fn prepare_wrld_record(record: &mut ParsedRecord) -> Result<Grid, String> {
    let subrecords = materialized_subrecords(record)?;
    let grid = grid_from_nam_bounds(&subrecords)?;

    record.subrecords = subrecords
        .into_iter()
        .filter(|s| !matches!(s.signature.as_str(), "OFST" | "CLSZ"))
        .collect();
    record.raw_payload = None;
    record.flags &= !COMPRESSED_RECORD_FLAG;

    let table_len = grid.entries() as usize * 4;
    for sig in ["OFST", "CLSZ"] {
        record.subrecords.push(ParsedSubrecord {
            signature: SmolStr::new(sig),
            data: Bytes::from(vec![0u8; table_len]),
            semantic_type: None,
        });
    }
    Ok(grid)
}

fn record_editor_id(record: &ParsedRecord) -> String {
    effective_subrecords_for_record(record)
        .iter()
        .find(|s| s.signature.as_str() == "EDID")
        .map(|s| {
            let end = s.data.iter().position(|&b| b == 0).unwrap_or(s.data.len());
            String::from_utf8_lossy(&s.data[..end]).into_owned()
        })
        .unwrap_or_else(|| format!("{:08X}", record.form_id))
}

fn materialized_subrecords(record: &ParsedRecord) -> Result<Vec<ParsedSubrecord>, String> {
    if !record.subrecords.is_empty() {
        return Ok(record.subrecords.clone());
    }
    let Some(raw) = &record.raw_payload else {
        return Ok(Vec::new());
    };
    if (record.flags & COMPRESSED_RECORD_FLAG) != 0 {
        decode_compressed_subrecords_from_payload(raw).map(|decoded| decoded.subrecords)
    } else {
        split_record_payload(raw)
    }
}

fn strip_tables(record: &mut ParsedRecord) {
    if record
        .subrecords
        .iter()
        .any(|s| matches!(s.signature.as_str(), "OFST" | "CLSZ"))
    {
        record
            .subrecords
            .retain(|s| !matches!(s.signature.as_str(), "OFST" | "CLSZ"));
        record.raw_payload = None;
    }
}

fn grid_from_nam_bounds(subrecords: &[ParsedSubrecord]) -> Result<Grid, String> {
    let bounds = |sig: &str| -> Result<(f32, f32), String> {
        let sub = subrecords
            .iter()
            .find(|s| s.signature.as_str() == sig)
            .ok_or_else(|| format!("missing {sig}"))?;
        if sub.data.len() < 8 {
            return Err(format!("{sig} shorter than 8 bytes"));
        }
        Ok((
            f32::from_le_bytes(sub.data[0..4].try_into().unwrap()),
            f32::from_le_bytes(sub.data[4..8].try_into().unwrap()),
        ))
    };
    let (min_wx, min_wy) = bounds("NAM0")?;
    let (max_wx, max_wy) = bounds("NAM9")?;

    let cell = |v: f32, label: &str| -> Result<i64, String> {
        let c = v / CELL_GRID_UNITS;
        if !c.is_finite() || c.fract() != 0.0 {
            return Err(format!(
                "{label} {v} is not cell-aligned; engine grid derivation unverified for unaligned bounds"
            ));
        }
        Ok(c as i64)
    };
    let min_x = cell(min_wx, "NAM0.x")?;
    let min_y = cell(min_wy, "NAM0.y")?;
    let max_x = cell(max_wx, "NAM9.x")?;
    let max_y = cell(max_wy, "NAM9.y")?;
    if [min_x, min_y, max_x, max_y]
        .iter()
        .any(|c| c.unsigned_abs() > 1_000_000)
    {
        return Err(format!(
            "implausible cell bounds ({min_x},{min_y})..({max_x},{max_y})"
        ));
    }
    if max_x < min_x || max_y < min_y {
        return Err(format!(
            "inverted bounds: ({min_x},{min_y})..({max_x},{max_y})"
        ));
    }
    let grid = Grid {
        min_x,
        min_y,
        width: max_x - min_x + 1,
        height: max_y - min_y + 1,
    };
    if grid.entries() == 0 || grid.entries() > MAX_GRID_ENTRIES {
        return Err(format!("implausible grid {}x{}", grid.width, grid.height));
    }
    Ok(grid)
}

/// Advance `cursor` across the group's serialized bytes exactly as the writer
/// lays them out, recording every exterior sub-block CELL. Returns the group's
/// total serialized size.
fn measure_group(
    group: &ParsedGroup,
    header_size: usize,
    cursor: &mut u64,
    cells: &mut Vec<CellEntry>,
    record_len: &mut impl FnMut(&ParsedRecord, usize) -> EspResult<u64>,
) -> EspResult<u64> {
    let start = *cursor;
    *cursor += header_size as u64;
    let indexing = group.group_type == EXTERIOR_CELL_SUBBLOCK;
    let mut i = 0;
    while i < group.children.len() {
        match &group.children[i] {
            ParsedItem::Group(inner) => {
                measure_group(inner, header_size, cursor, cells, record_len)?;
            }
            ParsedItem::Record(record) => {
                let record_start = *cursor;
                let len = record_len(record, header_size)?;
                *cursor += len;
                if record.signature.as_str() == "CELL" {
                    let mut children_len = 0u64;
                    if let Some(ParsedItem::Group(cell_children)) = group.children.get(i + 1) {
                        if cell_children.group_type == CELL_CHILD_GROUP {
                            children_len =
                                measure_group(cell_children, header_size, cursor, cells, record_len)?;
                            i += 1;
                        }
                    }
                    if indexing {
                        cells.push(CellEntry {
                            xy: cell_grid_coords(record),
                            rel_offset: record_start,
                            cell_size: len + children_len + CLSZ_TRAILING_PAD,
                        });
                    }
                }
            }
        }
        i += 1;
    }
    Ok(*cursor - start)
}

fn cell_grid_coords(record: &ParsedRecord) -> Option<(i64, i64)> {
    let subrecords = effective_subrecords_for_record(record);
    let xclc = subrecords.iter().find(|s| s.signature.as_str() == "XCLC")?;
    if xclc.data.len() < 8 {
        return None;
    }
    let x = i32::from_le_bytes(xclc.data[0..4].try_into().unwrap());
    let y = i32::from_le_bytes(xclc.data[4..8].try_into().unwrap());
    Some((x as i64, y as i64))
}

pub fn plugin_handle_rebuild_worldspace_cell_offsets_json(
    handle_id: u64,
) -> EspResult<String> {
    let mut store = plugin_handle_store_ref().lock().unwrap();
    let slot = store
        .get_mut(&handle_id)
        .ok_or_else(|| EspError::key(format!("unknown plugin handle: {handle_id}")))?;
    let payload = rebuild_worldspace_cell_offsets(&mut slot.parsed)?;
    if payload.worldspaces_rebuilt > 0 {
        slot.clear_record_count_cache();
        slot.invalidate_sections();
    }
    serde_json::to_string(&payload).map_err(|err| {
        EspError::value(format!("failed to encode cell offsets result: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(signature: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(signature),
            data: Bytes::from(data),
            semantic_type: None,
        }
    }

    fn edid(name: &str) -> ParsedSubrecord {
        let mut data = name.as_bytes().to_vec();
        data.push(0);
        sub("EDID", data)
    }

    fn nam_pair(min_cell: i32, max_cell: i32) -> [ParsedSubrecord; 2] {
        let lo = (min_cell as f32) * CELL_GRID_UNITS;
        let hi = (max_cell as f32) * CELL_GRID_UNITS;
        [
            sub("NAM0", [lo.to_le_bytes(), lo.to_le_bytes()].concat()),
            sub("NAM9", [hi.to_le_bytes(), hi.to_le_bytes()].concat()),
        ]
    }

    fn record(signature: &str, form_id: u32, subs: Vec<ParsedSubrecord>) -> ParsedItem {
        ParsedItem::Record(ParsedRecord {
            signature: SmolStr::new(signature),
            form_id,
            flags: 0,
            version_control: 0,
            form_version: Some(131),
            version2: Some(1),
            subrecords: subs,
            raw_payload: None,
            parse_error: None,
        })
    }

    fn cell_subs(x: i32, y: i32, filler: usize) -> Vec<ParsedSubrecord> {
        vec![
            sub("DATA", vec![2, 0]),
            sub("XCLC", [x.to_le_bytes(), y.to_le_bytes()].concat().to_vec()),
            sub("MHDT", vec![0xAB; filler]),
        ]
    }

    fn compressed_cell(form_id: u32, x: i32, y: i32, filler: usize, lazy: bool) -> ParsedItem {
        let subs = cell_subs(x, y, filler);
        if lazy {
            let payload = compress_subrecords_payload(&subs).expect("compress cell payload");
            ParsedItem::Record(ParsedRecord {
                signature: SmolStr::new("CELL"),
                form_id,
                flags: COMPRESSED_RECORD_FLAG,
                version_control: 0,
                form_version: Some(131),
                version2: Some(1),
                subrecords: Vec::new(),
                raw_payload: Some(Bytes::from(payload)),
                parse_error: None,
            })
        } else {
            let ParsedItem::Record(mut rec) = record("CELL", form_id, subs) else {
                unreachable!()
            };
            rec.flags = COMPRESSED_RECORD_FLAG;
            ParsedItem::Record(rec)
        }
    }

    fn group(group_type: i32, label: [u8; 4], children: Vec<ParsedItem>) -> ParsedItem {
        ParsedItem::Group(ParsedGroup {
            label,
            group_type,
            tail: Bytes::new(),
            children,
        })
    }

    fn cell_children_group(cell_form_id: u32, temp_children: Vec<ParsedItem>) -> ParsedItem {
        group(
            CELL_CHILD_GROUP,
            cell_form_id.to_le_bytes(),
            vec![group(
                TEMPORARY_GROUP,
                cell_form_id.to_le_bytes(),
                temp_children,
            )],
        )
    }

    fn land(form_id: u32, filler: usize) -> ParsedItem {
        record("LAND", form_id, vec![sub("DATA", vec![0x11; filler])])
    }

    const WRLD_ID: u32 = 0x0000_0F99;

    fn worldspace_plugin(min_cell: i32, max_cell: i32, lazy_cells: bool) -> ParsedPlugin {
        // Persistent cell shares XCLC (0,0) with the wilderness (0,0) cell; the
        // table must point at the latter.
        let persistent = compressed_cell(0x100, 0, 0, 4, lazy_cells);
        let mut sub_block = Vec::new();
        for (i, (x, y)) in [(0, 0), (1, 0), (0, 1)].iter().enumerate() {
            let cell_id = 0x200 + i as u32;
            sub_block.push(compressed_cell(cell_id, *x, *y, 8 + i * 32, lazy_cells));
            sub_block.push(cell_children_group(
                cell_id,
                vec![land(0x300 + i as u32, 16 + i * 8)],
            ));
        }
        let wrld_subs = {
            let mut subs = vec![edid("TESTWORLD")];
            subs.extend(nam_pair(min_cell, max_cell));
            subs.push(sub("DNAM", vec![0; 8]));
            subs
        };
        let children = group(
            1,
            WRLD_ID.to_le_bytes(),
            vec![
                persistent,
                cell_children_group(0x100, vec![land(0x301, 4)]),
                group(
                    EXTERIOR_CELL_BLOCK,
                    [0, 0, 0, 0],
                    vec![group(EXTERIOR_CELL_SUBBLOCK, [0, 0, 0, 0], sub_block)],
                ),
            ],
        );
        let mut header = ParsedPluginHeader::default_for_test();
        header.masters = vec!["Fallout4.esm".to_string()];
        ParsedPlugin {
            plugin_name: "Test.esm".to_string(),
            file_path: String::new(),
            header_size: MODERN_HEADER_SIZE,
            header,
            root_items: vec![group(
                0,
                *b"WRLD",
                vec![record("WRLD", WRLD_ID, wrld_subs), children],
            )],
            game: Some("fo4".to_string()),
        }
    }

    fn wrld_record(plugin: &ParsedPlugin) -> &ParsedRecord {
        for item in &plugin.root_items {
            if let ParsedItem::Group(g) = item {
                for child in &g.children {
                    if let ParsedItem::Record(r) = child {
                        if r.signature.as_str() == "WRLD" {
                            return r;
                        }
                    }
                }
            }
        }
        panic!("no WRLD record");
    }

    fn table(plugin: &ParsedPlugin, sig: &str) -> Vec<u32> {
        let rec = wrld_record(plugin);
        let data = &rec
            .subrecords
            .iter()
            .find(|s| s.signature.as_str() == sig)
            .unwrap_or_else(|| panic!("no {sig}"))
            .data;
        data.chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    // Independent byte-level walker: locate the WRLD record and every CELL in
    // the serialized bytes, byte-scanning rather than reusing the measure-walk.
    fn scan_serialized(bytes: &[u8]) -> (usize, Vec<(u32, usize)>) {
        let tes4_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let mut pos = MODERN_HEADER_SIZE + tes4_size;
        let mut wrld_pos = None;
        let mut cell_positions = Vec::new();
        fn walk(
            bytes: &[u8],
            start: usize,
            end: usize,
            wrld_pos: &mut Option<usize>,
            cells: &mut Vec<(u32, usize)>,
        ) {
            let mut pos = start;
            while pos < end {
                if &bytes[pos..pos + 4] == b"GRUP" {
                    let gsize =
                        u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
                    walk(
                        bytes,
                        pos + MODERN_HEADER_SIZE,
                        pos + gsize,
                        wrld_pos,
                        cells,
                    );
                    pos += gsize;
                    continue;
                }
                let dsize =
                    u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
                let form_id = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
                match &bytes[pos..pos + 4] {
                    b"WRLD" => *wrld_pos = Some(pos),
                    b"CELL" => cells.push((form_id, pos)),
                    _ => {}
                }
                pos += MODERN_HEADER_SIZE + dsize;
            }
        }
        while pos < bytes.len() {
            let gsize = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            walk(
                bytes,
                pos + MODERN_HEADER_SIZE,
                pos + gsize,
                &mut wrld_pos,
                &mut cell_positions,
            );
            pos += gsize;
        }
        (wrld_pos.expect("WRLD in serialized bytes"), cell_positions)
    }

    fn through_authoring(plugin: &ParsedPlugin) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("yaml");
        let output = dir.path().join(&plugin.plugin_name);
        export_authoring_dir_no_py(plugin, &LocalizedStringsState::default(), &source, "yaml")
            .unwrap();
        build_authoring_dir_streaming_native(
            source.to_str().unwrap(),
            output.to_str().unwrap(),
            Some("fo4"),
            Some(1),
            None,
        )
        .unwrap();
        std::fs::read(output).unwrap()
    }

    fn authored_world(plugin: &mut ParsedPlugin) -> &mut ParsedRecord {
        let ParsedItem::Group(top) = &mut plugin.root_items[0] else {
            unreachable!()
        };
        let ParsedItem::Record(world) = &mut top.children[0] else {
            unreachable!()
        };
        world
    }

    fn set_entry(plugin: &mut ParsedPlugin, signature: &str, index: usize, value: u32) {
        let record = authored_world(plugin);
        let field = record
            .subrecords
            .iter_mut()
            .find(|s| s.signature == signature)
            .unwrap();
        let mut bytes = field.data.to_vec();
        bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        field.data = Bytes::from(bytes);
    }

    #[test]
    fn authoring_replaces_copied_worldspace_offsets() {
        let mut plugin = worldspace_plugin(-96, 96, false);
        plugin.plugin_name = "Override.esp".into();
        let original = through_authoring(&plugin);
        assert!(!original.windows(4).any(|s| s == b"OFST" || s == b"CLSZ"));
        let world = authored_world(&mut plugin);
        let mut inherited = vec![0; 193 * 193 * 4];
        for row in inherited.chunks_exact_mut(193 * 4).take(192) {
            row[..192 * 4].fill(0xAB);
        }
        world.subrecords.push(sub("OFST", inherited.clone()));
        world.subrecords.push(sub("CLSZ", inherited));
        let rebuilt = through_authoring(&plugin);
        assert_eq!(
            rebuilt.len(),
            original.len(),
            "sparse override kept inherited tables"
        );
        assert_eq!(rebuilt, original);
    }

    #[test]
    fn authoring_drops_malformed_tables_and_excludes_the_persistent_cell() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        let original = through_authoring(&plugin);
        let world = authored_world(&mut plugin);
        world.subrecords.push(sub("OFST", vec![0; 100]));
        world.subrecords.push(sub("CLSZ", vec![0; 4]));
        assert_eq!(through_authoring(&plugin), original);

        rebuild_worldspace_cell_offsets(&mut plugin).unwrap();
        let ParsedItem::Group(top) = &mut plugin.root_items[0] else {
            unreachable!()
        };
        let ParsedItem::Group(children) = &mut top.children[1] else {
            unreachable!()
        };
        children.children.truncate(2);
        let bytes = through_authoring(&plugin);
        assert_eq!(scan_serialized(&bytes).1.len(), 1);
        strip_tables(authored_world(&mut plugin));
        assert_eq!(bytes, through_authoring(&plugin));
    }

    #[test]
    fn authoring_keeps_valid_offsets_and_corrects_stale_sizes() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        rebuild_worldspace_cell_offsets(&mut plugin).unwrap();
        let offset = table(&plugin, "OFST")[12];
        set_entry(&mut plugin, "OFST", 12, offset + 1);
        let bytes = through_authoring(&plugin);
        let (start, cells) = scan_serialized(&bytes);
        let mut parsed = parse_plugin_bytes(
            bytes.clone().into(),
            plugin.plugin_name,
            String::new(),
            plugin.game,
        )
        .unwrap();
        let offsets = table(&parsed, "OFST");
        let sizes = table(&parsed, "CLSZ");
        assert_eq!(offsets.iter().filter(|&&v| v != 0).count(), 3);
        for (index, id) in [(12, 0x200), (13, 0x201), (17, 0x202)] {
            let at = start + offsets[index] as usize;
            assert!(cells.contains(&(id, at)));
            let record = 24 + read_u32(&bytes, at + 4).unwrap();
            let children = read_u32(&bytes, at + record as usize + 4).unwrap();
            assert_eq!(sizes[index], record + children + 24);
        }
        assert_eq!(through_authoring(&parsed), bytes);
        set_entry(&mut parsed, "CLSZ", 17, sizes[17] + 1);
        assert_eq!(
            through_authoring(&parsed),
            bytes,
            "stale CLSZ alone needs repair"
        );
        let exact_size = sizes[17] - CLSZ_TRAILING_PAD as u32;
        set_entry(&mut parsed, "CLSZ", 17, exact_size);
        let at = bytes.windows(4).position(|s| s == b"CLSZ").unwrap() + 6 + 17 * 4;
        let mut expected = bytes;
        expected[at..at + 4].copy_from_slice(&exact_size.to_le_bytes());
        assert_eq!(
            through_authoring(&parsed),
            expected,
            "DLC lengths must survive byte-exact"
        );
    }

    #[test]
    fn keystone_offsets_land_on_cell_headers_in_serialized_bytes() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        let payload = rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        assert_eq!(payload.worldspaces_rebuilt, 1);
        assert_eq!(payload.cells_indexed, 3);
        assert_eq!(payload.cells_out_of_rect, 0);
        assert_eq!(payload.duplicate_grid_cells, 0);

        let ofst = table(&plugin, "OFST");
        let clsz = table(&plugin, "CLSZ");
        assert_eq!(ofst.len(), 25);
        assert_eq!(clsz.len(), 25);

        let bytes = build_plugin_bytes(&mut plugin).expect("serialize");
        let (wrld_pos, cells) = scan_serialized(&bytes);

        let grid = Grid {
            min_x: -2,
            min_y: -2,
            width: 5,
            height: 5,
        };
        let mut nonzero = 0;
        for (x, y, cell_id) in [(0i64, 0i64, 0x200u32), (1, 0, 0x201), (0, 1, 0x202)] {
            let idx = grid.index_of(x, y).unwrap();
            let target = wrld_pos + ofst[idx] as usize;
            assert_eq!(&bytes[target..target + 4], b"CELL", "OFST({x},{y})");
            let form_id = u32::from_le_bytes(bytes[target + 12..target + 16].try_into().unwrap());
            assert_eq!(form_id, cell_id, "OFST({x},{y}) form id");
            let dsize =
                u32::from_le_bytes(bytes[target + 4..target + 8].try_into().unwrap()) as usize;
            let rec_total = MODERN_HEADER_SIZE + dsize;
            let gsize = u32::from_le_bytes(
                bytes[target + rec_total + 4..target + rec_total + 8]
                    .try_into()
                    .unwrap(),
            ) as usize;
            assert_eq!(
                clsz[idx] as usize,
                rec_total + gsize + 24,
                "CLSZ({x},{y}) must be record + children group + 24"
            );
            nonzero += 1;
        }
        assert_eq!(
            ofst.iter().filter(|v| **v != 0).count(),
            nonzero,
            "no stray nonzero OFST entries"
        );
        // The persistent cell (also XCLC 0,0) must not win the (0,0) slot.
        let persistent_pos = cells.iter().find(|(id, _)| *id == 0x100).unwrap().1;
        let idx00 = grid.index_of(0, 0).unwrap();
        assert_ne!(wrld_pos + ofst[idx00] as usize, persistent_pos);
    }

    #[test]
    fn save_rebuilds_offsets_a_later_pass_made_stale() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        assert_eq!(refresh_stale_worldspace_cell_offsets(&mut plugin).unwrap(), 0, "a current table is kept");

        // After the phase: the first cell loses its placed ref and the second grows, as the null-slot gate does.
        let ParsedItem::Group(top) = &mut plugin.root_items[0] else { unreachable!() };
        let ParsedItem::Group(world) = &mut top.children[1] else { unreachable!() };
        let ParsedItem::Group(block) = &mut world.children[2] else { unreachable!() };
        let ParsedItem::Group(sub_block) = &mut block.children[0] else { unreachable!() };
        let ParsedItem::Group(first_children) = &mut sub_block.children[1] else { unreachable!() };
        let ParsedItem::Group(first_temporary) = &mut first_children.children[0] else { unreachable!() };
        first_temporary.children.clear();
        let ParsedItem::Group(second_children) = &mut sub_block.children[3] else { unreachable!() };
        let ParsedItem::Group(second_temporary) = &mut second_children.children[0] else { unreachable!() };
        second_temporary.children.push(land(0x310, 40));
        {
            let ParsedItem::Group(top) = &plugin.root_items[0] else { unreachable!() };
            assert!(stored_ofst_is_stale(top, 0, 1, MODERN_HEADER_SIZE).unwrap());
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Stale.esm");
        let mut final_plugin = plugin.clone();
        super::io::save_parsed_plugin_no_py(&mut plugin, &LocalizedStringsState::default(), path.to_str().unwrap(), false)
            .expect("save");
        let bytes = source_vfs::read(&path).unwrap();
        let path = dir.path().join("Final.esm");
        let report = super::io::save_parsed_plugin_no_py(&mut final_plugin, &LocalizedStringsState::default(), path.to_str().unwrap(), true).unwrap();
        assert_eq!(report.cells_indexed, 3);
        assert_eq!(source_vfs::read(&path).unwrap(), bytes);
        let (wrld_pos, _) = scan_serialized(&bytes);
        let ofst = table(&plugin, "OFST");
        let grid = Grid { min_x: -2, min_y: -2, width: 5, height: 5 };
        for (x, y, cell_id) in [(0i64, 0i64, 0x200u32), (1, 0, 0x201), (0, 1, 0x202)] {
            let target = wrld_pos + ofst[grid.index_of(x, y).unwrap()] as usize;
            assert_eq!(&bytes[target..target + 4], b"CELL", "OFST({x},{y})");
            assert_eq!(u32::from_le_bytes(bytes[target + 12..target + 16].try_into().unwrap()), cell_id);
        }
        assert_eq!(ofst.iter().filter(|v| **v != 0).count(), 3);
    }

    #[test]
    fn streamed_rebuild_matches_measured_tables_bytes_and_diagnostics() {
        let mut plugin = worldspace_plugin(-64, 64, true);
        let ParsedItem::Group(top) = &mut plugin.root_items[0] else { unreachable!() };
        let ParsedItem::Record(wrld) = &mut top.children[0] else { unreachable!() };
        wrld.flags |= COMPRESSED_RECORD_FLAG;
        wrld.raw_payload = Some(compress_subrecords_payload(&wrld.subrecords).unwrap().into());
        wrld.subrecords.clear();
        let ParsedItem::Group(world) = &mut top.children[1] else { unreachable!() };
        let ParsedItem::Group(block) = &mut world.children[2] else { unreachable!() };
        let ParsedItem::Group(subblock) = &mut block.children[0] else { unreachable!() };
        let ParsedItem::Record(first) = &mut subblock.children[0] else { unreachable!() };
        let mut raw = first.raw_payload.take().unwrap().to_vec();
        *raw.last_mut().unwrap() ^= 0x80;
        first.raw_payload = Some(raw.into());
        subblock.children.push(compressed_cell(0x200, 0, 0, 32, false));
        subblock.children.push(compressed_cell(0x201, 65, 0, 32, true));
        subblock.children.push(record("CELL", 0x202, Vec::new()));
        let second = top.children.clone();
        top.children.extend(second);

        let mut reference = plugin.clone();
        let expected_report = rebuild_worldspace_cell_offsets(&mut reference).unwrap();
        let expected = build_plugin_bytes(&mut reference).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worlds.esm");
        let actual_report = super::io::save_parsed_plugin_no_py(
            &mut plugin, &LocalizedStringsState::default(), path.to_str().unwrap(), true,
        ).unwrap();
        assert_eq!(serde_json::to_value(&actual_report).unwrap(), serde_json::to_value(&expected_report).unwrap());
        assert_eq!((actual_report.worldspaces_rebuilt, actual_report.duplicate_grid_cells,
            actual_report.cells_out_of_rect, actual_report.cells_missing_xclc), (2, 2, 2, 2));
        assert_eq!(std::fs::read(path).unwrap(), expected);
        assert_eq!(build_plugin_bytes(&mut plugin).unwrap(), expected);
    }

    #[test]
    fn failed_streamed_rebuild_preserves_live_tables_and_retry() {
        let mut plugin = worldspace_plugin(-64, 64, true);
        let ParsedItem::Group(top) = &mut plugin.root_items[0] else { unreachable!() };
        top.children.extend(top.children.clone());
        let mut reference = plugin.clone();
        let report = rebuild_worldspace_cell_offsets(&mut reference).unwrap();
        let expected = build_plugin_bytes(&mut reference).unwrap();
        for capacity in [0, expected.len() / 2] {
            let mut interrupted = plugin.clone();
            let mut bytes = vec![0; capacity];
            let error = super::io::write_plugin_rebuilding_offsets_to(
                &mut interrupted, &mut std::io::Cursor::new(bytes.as_mut_slice()),
            ).err().expect("write past fixed capacity should fail");
            assert!(matches!(error, EspError::Io(_)));
            assert_eq!(build_plugin_bytes(&mut interrupted).unwrap(), expected);
            let mut retry = std::io::Cursor::new(Vec::new());
            let retried = super::io::write_plugin_rebuilding_offsets_to(&mut interrupted, &mut retry).unwrap();
            assert_eq!(serde_json::to_value(retried).unwrap(), serde_json::to_value(&report).unwrap());
            assert_eq!(retry.into_inner(), expected);
        }
    }

    #[test]
    fn rebuild_after_save_and_lazy_reload_is_byte_stable() {
        let mut plugin = worldspace_plugin(-2, 2, true);
        rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        let bytes = build_plugin_bytes(&mut plugin).expect("serialize");

        let dir = std::env::temp_dir().join("esp_worldspace_offsets_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("roundtrip_{}.esm", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let mut reloaded =
            parse_plugin_file_lazy_compressed(path.to_str().unwrap(), Some("fo4".to_string()))
                .expect("reload");
        std::fs::remove_file(&path).ok();

        rebuild_worldspace_cell_offsets(&mut reloaded).expect("rebuild on reload");
        let bytes2 = build_plugin_bytes(&mut reloaded).expect("serialize reloaded");
        assert_eq!(bytes, bytes2);
    }

    #[test]
    fn large_grid_tables_round_trip_through_xxxx_framing() {
        // 129x129 grid: 66564-byte tables force XXXX framing.
        let mut plugin = worldspace_plugin(-64, 64, false);
        rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        let entries = 129usize * 129;
        assert_eq!(table(&plugin, "OFST").len(), entries);

        let bytes = build_plugin_bytes(&mut plugin).expect("serialize");
        assert!(
            bytes.windows(4).any(|w| w == b"XXXX"),
            "expected XXXX framing"
        );
        let (wrld_pos, _) = scan_serialized(&bytes);
        let dsize = u32::from_le_bytes(bytes[wrld_pos + 4..wrld_pos + 8].try_into().unwrap());
        let payload = Bytes::copy_from_slice(
            &bytes[wrld_pos + MODERN_HEADER_SIZE..wrld_pos + MODERN_HEADER_SIZE + dsize as usize],
        );
        let subs = split_record_payload(&payload).expect("parse WRLD payload");
        let ofst = subs
            .iter()
            .find(|s| s.signature.as_str() == "OFST")
            .expect("OFST after round trip");
        assert_eq!(ofst.data.len(), entries * 4);
        let tail: Vec<&str> = subs
            .iter()
            .rev()
            .take(2)
            .map(|s| s.signature.as_str())
            .collect();
        assert_eq!(
            tail,
            ["CLSZ", "OFST"],
            "tables must be the last two subrecords"
        );
    }

    #[test]
    fn blockless_worldspace_gets_no_tables_and_sheds_stale_ones() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        if let ParsedItem::Group(top) = &mut plugin.root_items[0] {
            if let ParsedItem::Record(r) = &mut top.children[0] {
                r.subrecords.push(sub("OFST", vec![1, 2, 3, 4]));
                r.subrecords.push(sub("CLSZ", vec![1, 2, 3, 4]));
            }
            if let ParsedItem::Group(children) = &mut top.children[1] {
                children.children.retain(
                    |c| !matches!(c, ParsedItem::Group(g) if g.group_type == EXTERIOR_CELL_BLOCK),
                );
            }
        }
        let payload = rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        assert_eq!(payload.worldspaces_rebuilt, 0);
        assert!(payload.warnings.is_empty());
        assert!(
            wrld_record(&plugin)
                .subrecords
                .iter()
                .all(|s| !matches!(s.signature.as_str(), "OFST" | "CLSZ"))
        );
    }

    #[test]
    fn cell_without_children_group_sizes_record_plus_pad() {
        let mut plugin = worldspace_plugin(-2, 2, false);
        if let ParsedItem::Group(top) = &mut plugin.root_items[0] {
            if let ParsedItem::Group(children) = &mut top.children[1] {
                if let ParsedItem::Group(block) = &mut children.children[2] {
                    if let ParsedItem::Group(sub_block) = &mut block.children[0] {
                        sub_block
                            .children
                            .push(compressed_cell(0x400, 2, 2, 4, false));
                    }
                }
            }
        }
        let payload = rebuild_worldspace_cell_offsets(&mut plugin).expect("rebuild");
        assert_eq!(payload.cells_indexed, 4);

        let ofst = table(&plugin, "OFST");
        let clsz = table(&plugin, "CLSZ");
        let grid = Grid {
            min_x: -2,
            min_y: -2,
            width: 5,
            height: 5,
        };
        let idx = grid.index_of(2, 2).unwrap();
        let bytes = build_plugin_bytes(&mut plugin).expect("serialize");
        let (wrld_pos, _) = scan_serialized(&bytes);
        let target = wrld_pos + ofst[idx] as usize;
        assert_eq!(&bytes[target..target + 4], b"CELL");
        let dsize = u32::from_le_bytes(bytes[target + 4..target + 8].try_into().unwrap()) as usize;
        assert_eq!(clsz[idx] as usize, MODERN_HEADER_SIZE + dsize + 24);
    }
}
