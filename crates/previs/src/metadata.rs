//! CELL previs/precombine metadata (VISI, RVIS, PCMB, XPRI, XCRI).

use std::io::{BufReader, BufWriter, Read, Seek, Write};
#[cfg(test)]
use std::io::SeekFrom;
use std::path::Path;

use rustc_hash::FxHashMap;

use crate::error::{PrevisError, Result};
use crate::cell_offsets::{CellOffsets, CellOffsetsReport, EXTERIOR_CELL_SUB_BLOCK, IndexedCell, WORLD_TOP_GROUP_LABEL, cell_grid_coords};
use crate::plugin::{COMPRESSED_FLAG, HEADER_SIZE, Plugin, RecordRef, SubrecordIter};

pub(crate) const REPLACED: [&[u8; 4]; 5] = [b"PCMB", b"RVIS", b"VISI", b"XCRI", b"XPRI"];

/// CELL records in the plugin (overrides included: the winning record's
/// plugin owns a CELL's precombine files) carrying any precombine or previs stamp.
pub fn stamped_cells(plugin: &Plugin) -> Result<Vec<u32>> {
    let mut cells = Vec::new();
    for record in plugin.records_of(b"CELL") {
        if plugin.subrecords_at(&record)?.iter().any(|(signature, _)| REPLACED.contains(&&signature)) {
            cells.push(record.form_id);
        }
    }
    Ok(cells)
}

/// CK's packed generation date: `(year - 2000) << 9 | month << 5 | day`.
pub fn pack_generation_date(year: i32, month: u32, day: u32) -> Result<u16> {
    let year_offset = year - 2000;
    if !(0..=0x7F).contains(&year_offset) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(PrevisError::invalid("CK generation dates support 2000-01-01..2127-12-31"));
    }
    Ok(((year_offset as u16) << 9) | ((month as u16) << 5) | day as u16)
}

/// 2021-02-21, the date every conversion stamps on its CELLs (PCMB, VISI and the version-control
/// dates they gate). A run date would postdate the companion mods' shipped cell overrides, and
/// the engine drops precalc data dated after its CELL's stamp.
pub const CONVERSION_GENERATION_DATE: u16 = (21 << 9) | (2 << 5) | 21;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Xcri {
    pub mesh_ids: Vec<u32>,
    pub reference_mesh_pairs: Vec<(u32, u32)>,
}

impl Xcri {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 4 * self.mesh_ids.len() + 8 * self.reference_mesh_pairs.len());
        out.extend_from_slice(&(self.mesh_ids.len() as u32).to_le_bytes());
        out.extend_from_slice(&((self.reference_mesh_pairs.len() * 2) as u32).to_le_bytes());
        for id in &self.mesh_ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
        for (reference, mesh) in &self.reference_mesh_pairs {
            out.extend_from_slice(&reference.to_le_bytes());
            out.extend_from_slice(&mesh.to_le_bytes());
        }
        out
    }

    /// With previs, CK writes pairs grouped by mesh-ID order, sorted within.
    /// Retail has pairs naming a mesh outside the list (Fallout4.esm 00E071
    /// maps a ref to mesh 0); those are kept, after the grouped ones.
    pub fn normalized_for_previs(&self) -> Xcri {
        let mut sorted = self.reference_mesh_pairs.clone();
        sorted.sort();
        let mut pairs: Vec<(u32, u32)> = self
            .mesh_ids
            .iter()
            .flat_map(|mesh| sorted.iter().copied().filter(move |pair| pair.1 == *mesh))
            .collect();
        pairs.extend(sorted.iter().copied().filter(|pair| !self.mesh_ids.contains(&pair.1)));
        Xcri {
            mesh_ids: self.mesh_ids.clone(),
            reference_mesh_pairs: pairs,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CellMetadata {
    pub previs: bool,
    pub precombine: bool,
    pub root_visibility_cell: Option<u32>,
    pub previs_reference_ids: Vec<u32>,
    pub xcri: Option<Xcri>,
}

pub(crate) fn encode_subrecord(out: &mut Vec<u8>, signature: &[u8; 4], payload: &[u8]) {
    if payload.len() <= 0xFFFF {
        out.extend_from_slice(signature);
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    } else {
        out.extend_from_slice(b"XXXX\x04\0");
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(signature);
        out.extend_from_slice(&[0, 0]);
    }
    out.extend_from_slice(payload);
}

pub fn patch_cell_record(record: &[u8], decoded: &[u8], metadata: &CellMetadata, packed_date: u16) -> Result<Vec<u8>> {
    if record.len() < HEADER_SIZE || &record[..4] != b"CELL" {
        return Err(PrevisError::invalid("input is not a complete CELL record"));
    }
    if !metadata.previs && (metadata.root_visibility_cell.is_some() || !metadata.previs_reference_ids.is_empty()) {
        return Err(PrevisError::invalid("RVIS/XPRI metadata requires previs"));
    }
    if metadata.xcri.is_some() && !metadata.precombine {
        return Err(PrevisError::invalid("XCRI metadata requires precombine"));
    }
    let flags = u32::from_le_bytes(record[8..12].try_into().unwrap());
    let retained: Vec<([u8; 4], &[u8])> = SubrecordIter::new(decoded)
        .filter(|(signature, _)| !REPLACED.contains(&signature))
        .collect();
    let date = packed_date.to_le_bytes();
    let root = metadata.root_visibility_cell.map(u32::to_le_bytes);
    let mut inserted: Vec<([u8; 4], &[u8])> = Vec::new();
    if metadata.previs {
        inserted.push((*b"VISI", &date));
        if let Some(root) = &root {
            inserted.push((*b"RVIS", root));
        }
    }
    if metadata.precombine {
        inserted.push((*b"PCMB", &date));
    }
    let insertion = retained
        .iter()
        .position(|(signature, _)| signature == b"DATA")
        .map_or(retained.len(), |index| index + 1);

    let mut payload = Vec::with_capacity(decoded.len() + 64);
    for (signature, data) in retained[..insertion].iter().chain(&inserted).chain(&retained[insertion..]) {
        encode_subrecord(&mut payload, signature, data);
    }
    if !metadata.previs_reference_ids.is_empty() {
        let ids: Vec<u8> = metadata.previs_reference_ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        encode_subrecord(&mut payload, b"XPRI", &ids);
    }
    if let Some(xcri) = &metadata.xcri {
        let written = if metadata.previs { xcri.normalized_for_previs() } else { xcri.clone() };
        encode_subrecord(&mut payload, b"XCRI", &written.encode());
    }
    if flags & COMPRESSED_FLAG != 0 {
        let mut compressed = (payload.len() as u32).to_le_bytes().to_vec();
        let mut encoder = flate2::write::ZlibEncoder::new(&mut compressed, flate2::Compression::default());
        encoder
            .write_all(&payload)
            .and_then(|_| encoder.finish().map(|_| ()))
            .map_err(|e| PrevisError::io("compress CELL", e))?;
        payload = compressed;
    }
    let mut out = record[..HEADER_SIZE].to_vec();
    out[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

const CELL_CHILDREN_GROUP: u32 = 6;

/// While a CELL's records load, the runtime wipes its precalc data (XCRI,
/// VISI, PCMB) for any record whose version-control date is 0 or newer than
/// PCMB (1.11.221 0x2F1050 -> ClearPreCalcedData). Converted records carry
/// no date, so a stamped CELL and everything under it get the stamp's date.
fn date_version_control(header: &mut [u8], packed_date: u16) {
    let current = u16::from_le_bytes(header[16..18].try_into().unwrap());
    if current == 0 || current > packed_date {
        header[16..18].copy_from_slice(&packed_date.to_le_bytes());
    }
}

pub fn write_patched_plugin(
    plugin: &Plugin,
    output: &Path,
    cells: &FxHashMap<u32, CellMetadata>,
    packed_date: u16,
) -> Result<usize> {
    write_stamped(plugin, output, cells, packed_date, None).map(|(patched, _)| patched)
}

/// [`write_patched_plugin`] that also rebuilds every WRLD's OFST/CLSZ cell
/// seek tables against the stamped layout (see `cell_offsets`).
pub fn write_patched_plugin_with_cell_offsets(
    plugin: &Plugin,
    output: &Path,
    cells: &FxHashMap<u32, CellMetadata>,
    packed_date: u16,
) -> Result<(usize, CellOffsetsReport)> {
    let (patched, offsets) = write_stamped(plugin, output, cells, packed_date, Some(CellOffsets::default()))?;
    Ok((patched, offsets.map(|offsets| offsets.report).unwrap_or_default()))
}

fn write_stamped(
    plugin: &Plugin,
    output: &Path,
    cells: &FxHashMap<u32, CellMetadata>,
    packed_date: u16,
    offsets: Option<CellOffsets>,
) -> Result<(usize, Option<CellOffsets>)> {
    let file = std::fs::File::create(output).map_err(|e| PrevisError::io(output.display().to_string(), e))?;
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    let data = plugin.bytes();
    let header_size = HEADER_SIZE + u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    let io = |e| PrevisError::io(output.display().to_string(), e);
    writer.write_all(&data[..header_size]).map_err(io)?;
    let directory = output.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let mut replacements = tempfile::tempfile_in(directory).map_err(io)?;
    let (group_sizes, patched, offsets) = {
        let mut planner = Planner {
            plugin,
            spool: BufWriter::with_capacity(1 << 20, &mut replacements),
            cells,
            packed_date,
            group_sizes: FxHashMap::default(),
            patched: 0,
            offsets,
        };
        planner.plan_region(header_size, data.len(), 0, 0, &mut None)?;
        planner.spool.flush().map_err(io)?;
        (planner.group_sizes, planner.patched, planner.offsets)
    };
    replacements.rewind().map_err(io)?;
    let mut spool = BufReader::with_capacity(1 << 20, replacements);
    let empty = FxHashMap::default();
    let records = offsets.as_ref().map_or(&empty, |offsets| &offsets.records);
    copy_region(data, &mut writer, &mut spool, header_size, data.len(), cells, packed_date, false, &group_sizes, records)?;
    writer.flush().map_err(io)?;
    if patched != cells.len() {
        return Err(PrevisError::invalid(format!(
            "patched {patched} CELL records but {} were requested",
            cells.len()
        )));
    }
    Ok((patched, offsets))
}

/// A stage's CELL precombine/previs stamps: the patch it hands to the ESM writer instead of
/// rewriting the plugin file. `cells` maps each CELL to its new metadata (an empty one clears
/// stale stamps); each stamped CELL and every record under it take `date` (see
/// [`date_version_control`]).
#[derive(Clone, Debug, Default)]
pub struct CellStamps {
    pub cells: FxHashMap<u32, CellMetadata>,
    pub date: u16,
}

impl CellStamps {
    pub fn records(&self, plugin: &Plugin) -> Result<Vec<(u32, Vec<u8>)>> {
        let mut ids: Vec<u32> = self.cells.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .map(|form_id| {
                let reference = plugin
                    .record(form_id)
                    .filter(|record| &record.signature == b"CELL")
                    .ok_or_else(|| PrevisError::invalid(format!("CELL {form_id:08X} is not indexed")))?;
                let decoded = plugin.subrecords_at(&reference)?;
                let mut record = patch_cell_record(plugin.raw_record(&reference), decoded.raw(), &self.cells[&form_id], self.date)?;
                date_version_control(&mut record, self.date);
                Ok((form_id, record))
            })
            .collect()
    }
}

fn decode_xcri(data: &[u8]) -> Result<Xcri> {
    let word = |index: usize| data.get(index * 4..index * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let invalid = || PrevisError::invalid("XCRI is truncated");
    let meshes = word(0).ok_or_else(invalid)? as usize;
    let pair_words = word(1).ok_or_else(invalid)? as usize;
    if data.len() != 8 + 4 * (meshes + pair_words) || pair_words % 2 != 0 {
        return Err(invalid());
    }
    Ok(Xcri {
        mesh_ids: (0..meshes).map(|i| word(2 + i).unwrap()).collect(),
        reference_mesh_pairs: (0..pair_words / 2).map(|i| (word(2 + meshes + 2 * i).unwrap(), word(3 + meshes + 2 * i).unwrap())).collect(),
    })
}

/// Writes `target` to `output` carrying `previous`'s precombine and previs
/// stamps, for a rebuild whose placed references are unchanged. Fails, so the
/// caller regenerates instead, when the masters differ or a stamped CELL or a
/// stamped reference of the plugin's own is missing from `target`.
pub fn graft_stamps(previous: &Plugin, target: &Plugin, output: &Path) -> Result<usize> {
    let stamps = graft_patch(previous, target)?;
    write_patched_plugin(target, output, &stamps.cells, stamps.date)
}

pub fn graft_patch(previous: &Plugin, target: &Plugin) -> Result<CellStamps> {
    if previous.masters != target.masters {
        return Err(PrevisError::invalid("the previous plugin has different masters"));
    }
    let own = target.self_index();
    let present = |id: u32| id >> 24 != own || target.record(id).is_some();
    let mut cells = FxHashMap::default();
    let mut date = None;
    for record in previous.records_of(b"CELL") {
        let subrecords = previous.subrecords_at(&record)?;
        let mut metadata = CellMetadata::default();
        let mut stamped = false;
        for (signature, data) in subrecords.iter() {
            let stamp_date = || data.get(..2).map(|b| u16::from_le_bytes([b[0], b[1]]));
            match &signature {
                b"VISI" => (metadata.previs, stamped, date) = (true, true, date.or_else(stamp_date)),
                b"PCMB" => (metadata.precombine, stamped, date) = (true, true, date.or_else(stamp_date)),
                b"RVIS" => metadata.root_visibility_cell = crate::plugin::read_u32(data, 0),
                b"XPRI" => metadata.previs_reference_ids = data.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect(),
                b"XCRI" => metadata.xcri = Some(decode_xcri(data)?),
                _ => {}
            }
        }
        if !stamped {
            continue;
        }
        if target.record(record.form_id).is_none_or(|cell| &cell.signature != b"CELL") {
            return Err(PrevisError::invalid(format!("stamped CELL {:08X} is not in the new plugin", record.form_id)));
        }
        let references = metadata.xcri.iter().flat_map(|x| x.reference_mesh_pairs.iter().map(|p| p.0));
        if let Some(missing) = references.chain(metadata.previs_reference_ids.iter().copied()).chain(metadata.root_visibility_cell).find(|&id| !present(id)) {
            return Err(PrevisError::invalid(format!("stamped record {missing:08X} is not in the new plugin")));
        }
        cells.insert(record.form_id, metadata);
    }
    let Some(date) = date else {
        return Err(PrevisError::invalid("the previous plugin has no precombine or previs stamps"));
    };
    Ok(CellStamps { cells, date })
}

const REFERENCE_DELETED_OR_DISABLED: u32 = 0x0000_0020 | 0x0000_0800;

#[derive(PartialEq)]
struct PlacedGeometry {
    base: u32,
    transform: Vec<u8>,
    scale: Vec<u8>,
    swap: Vec<u8>,
    flags: u32,
}

/// A master's base counts as geometry: only the master knows its type, and masters match here.
fn is_combinable_base(plugin: &Plugin, raw: u32) -> bool {
    raw >> 24 != plugin.self_index() || plugin.record(raw).is_some_and(|base| matches!(&base.signature, b"STAT" | b"SCOL"))
}

fn cell_geometry(plugin: &Plugin, cell: u32, combined: &[u32]) -> Result<FxHashMap<u32, PlacedGeometry>> {
    let children = plugin.cells.get(&cell);
    let placed = children.into_iter().flat_map(|c| c.temporary.iter().chain(&c.persistent).copied());
    let mut geometry = FxHashMap::default();
    // Exterior persistent references combined here are children of the world's persistent CELL.
    for record in placed.chain(combined.iter().filter_map(|&id| plugin.record(id))) {
        if &record.signature != b"REFR" || geometry.contains_key(&record.form_id) {
            continue;
        }
        let fields = plugin.subrecords_at(&record)?;
        let Some(base) = fields.first(b"NAME").and_then(|d| crate::plugin::read_u32(d, 0)) else { continue };
        if !is_combinable_base(plugin, base) {
            continue;
        }
        let bytes = |signature: &[u8; 4]| fields.first(signature).unwrap_or_default().to_vec();
        geometry.insert(
            record.form_id,
            PlacedGeometry { base, transform: bytes(b"DATA"), scale: bytes(b"XSCL"), swap: bytes(b"XMSP"), flags: record.flags & REFERENCE_DELETED_OR_DISABLED },
        );
    }
    Ok(geometry)
}

fn land_heights(plugin: &Plugin, cell: u32) -> Result<Option<Vec<u8>>> {
    let Some(land) = plugin.cells.get(&cell).and_then(|c| c.temporary.iter().chain(&c.persistent).find(|r| &r.signature == b"LAND")) else {
        return Ok(None);
    };
    Ok(plugin.subrecords_at(land)?.first(b"VHGT").map(<[u8]>::to_vec))
}

fn base_model(plugin: &Plugin, raw: u32) -> Result<Vec<([u8; 4], Vec<u8>)>> {
    let Some(base) = plugin.record(raw) else { return Ok(Vec::new()) };
    let fields = plugin.subrecords_at(&base)?;
    Ok(fields.iter().filter(|(s, _)| matches!(s, b"MODL" | b"MODS" | b"ONAM" | b"DATA")).map(|(s, d)| (s, d.to_vec())).collect())
}

/// What makes `stamps`, grafted from `previous`, stale for `target`: combinable references added,
/// removed or changed in a stamped CELL, a changed base model, or changed land heights. References
/// are matched by FormID, so a run that renumbered them reports them as changed. Empty when every
/// stamp still describes `target`. Masters must already match ([`graft_patch`] checks them).
pub fn placed_geometry_changes(previous: &Plugin, target: &Plugin, stamps: &CellStamps) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    let mut bases = std::collections::BTreeSet::new();
    let mut cells: Vec<u32> = stamps.cells.keys().copied().collect();
    cells.sort_unstable();
    for cell in cells {
        let combined: Vec<u32> = stamps.cells[&cell].xcri.iter().flat_map(|x| x.reference_mesh_pairs.iter().map(|p| p.0)).collect();
        let before = cell_geometry(previous, cell, &combined)?;
        let after = cell_geometry(target, cell, &combined)?;
        let mut ids: Vec<u32> = before.keys().chain(after.keys()).copied().collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            match (before.get(&id), after.get(&id)) {
                (Some(_), None) => changes.push(format!("CELL {cell:08X}: reference {id:08X} removed")),
                (None, Some(_)) => changes.push(format!("CELL {cell:08X}: reference {id:08X} added")),
                (Some(old), Some(new)) if old != new => changes.push(format!("CELL {cell:08X}: reference {id:08X} moved or re-based")),
                (Some(old), Some(_)) if old.base >> 24 == previous.self_index() => {
                    bases.insert(old.base);
                }
                _ => {}
            }
        }
        if land_heights(previous, cell)? != land_heights(target, cell)? {
            changes.push(format!("CELL {cell:08X}: land heights changed"));
        }
    }
    for base in bases {
        if base_model(previous, base)? != base_model(target, base)? {
            changes.push(format!("base {base:08X}: model changed"));
        }
    }
    Ok(changes)
}

// Spool only changed CELLs; keeping all replacements or a whole WRLD in memory
// would trade the seek bottleneck for another peak on small machines. Rebuilt
// WRLD records stay in memory: their tables are a few bytes per grid cell.
struct Planner<'a, W: Write> {
    plugin: &'a Plugin,
    spool: W,
    cells: &'a FxHashMap<u32, CellMetadata>,
    packed_date: u16,
    group_sizes: FxHashMap<usize, u32>,
    patched: usize,
    offsets: Option<CellOffsets>,
}

impl<W: Write> Planner<'_, W> {
    /// Spools `start..end` (the body of a `group_type` GRUP) and returns its
    /// stamped size. While a world's cell offsets are rebuilt, `index` collects
    /// its exterior CELLs, `base` being the stamped offset of `start` from the
    /// WRLD record header.
    fn plan_region(&mut self, start: usize, end: usize, group_type: u32, base: u64, index: &mut Option<Vec<IndexedCell>>) -> Result<u64> {
        let plugin = self.plugin;
        let data = plugin.bytes();
        let io = |e| PrevisError::io("spool CELL stamps", e);
        let mut written = 0u64;
        let mut cursor = start;
        let mut open_cell: Option<usize> = None;
        while cursor < end {
            let size = u32::from_le_bytes(data[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
            if &data[cursor..cursor + 4] == b"GRUP" {
                let label = u32::from_le_bytes(data[cursor + 8..cursor + 12].try_into().unwrap());
                let kind = u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().unwrap());
                let (body, body_end) = (cursor + HEADER_SIZE, cursor + size);
                if kind == 0 && label == WORLD_TOP_GROUP_LABEL && let Some(offsets) = &mut self.offsets {
                    offsets.plan_top_group(plugin, body, body_end);
                }
                let world = self.offsets.as_mut().and_then(|offsets| offsets.take_children(cursor));
                let children = if let Some((world, world_len)) = world {
                    let mut cells = Some(Vec::new());
                    let children = self.plan_region(body, body_end, kind, world_len + HEADER_SIZE as u64, &mut cells)?;
                    self.offsets.as_mut().unwrap().finish_world(world, &cells.unwrap());
                    children
                } else {
                    self.plan_region(body, body_end, kind, base + written + HEADER_SIZE as u64, index)?
                };
                let total = HEADER_SIZE as u64 + children;
                if total != size as u64 {
                    let total = u32::try_from(total).map_err(|_| PrevisError::invalid("stamped GRUP exceeds 4 GiB"))?;
                    self.group_sizes.insert(cursor, total);
                }
                if kind == CELL_CHILDREN_GROUP && let (Some(cell), Some(cells)) = (open_cell, index.as_mut()) {
                    cells[cell].size += total;
                }
                open_cell = None;
                written += total;
                cursor += size;
                continue;
            }
            let total = HEADER_SIZE + size;
            let signature: [u8; 4] = data[cursor..cursor + 4].try_into().unwrap();
            let form_id = u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().unwrap());
            let length = if let Some(metadata) = self.cells.get(&form_id).filter(|_| &signature == b"CELL") {
                let reference = plugin.record(form_id).ok_or_else(|| PrevisError::invalid(format!("CELL {form_id:08X} is not indexed")))?;
                let decoded = plugin.subrecords_at(&reference)?;
                let mut replacement = patch_cell_record(&data[cursor..cursor + total], decoded.raw(), metadata, self.packed_date)?;
                date_version_control(&mut replacement, self.packed_date);
                self.spool.write_all(&(replacement.len() as u64).to_le_bytes()).map_err(io)?;
                self.spool.write_all(&replacement).map_err(io)?;
                self.patched += 1;
                replacement.len() as u64
            } else {
                self.offsets.as_ref().and_then(|offsets| offsets.record_len(cursor)).unwrap_or(total as u64)
            };
            open_cell = None;
            if &signature == b"CELL" && group_type == EXTERIOR_CELL_SUB_BLOCK && let Some(cells) = index.as_mut() {
                let flags = u32::from_le_bytes(data[cursor + 8..cursor + 12].try_into().unwrap());
                let reference = RecordRef { signature, offset: cursor, form_id, flags };
                // As the esp reader, an undecodable CELL has no XCLC.
                let xy = plugin.subrecords_at(&reference).ok().and_then(|decoded| cell_grid_coords(decoded.raw()));
                cells.push(IndexedCell { xy, offset: base + written, size: length });
                open_cell = Some(cells.len() - 1);
            }
            written += length;
            cursor += total;
        }
        Ok(written)
    }
}

fn copy_region(
    data: &[u8],
    writer: &mut impl Write,
    spool: &mut impl Read,
    start: usize,
    end: usize,
    cells: &FxHashMap<u32, CellMetadata>,
    packed_date: u16,
    in_stamped_cell: bool,
    group_sizes: &FxHashMap<usize, u32>,
    records: &FxHashMap<usize, Vec<u8>>,
) -> Result<()> {
    let io = |e| PrevisError::io("write plugin", e);
    let mut cursor = start;
    while cursor < end {
        let size = u32::from_le_bytes(data[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
        if &data[cursor..cursor + 4] == b"GRUP" {
            let mut header = [0u8; HEADER_SIZE];
            header.copy_from_slice(&data[cursor..cursor + HEADER_SIZE]);
            if let Some(size) = group_sizes.get(&cursor) {
                header[4..8].copy_from_slice(&size.to_le_bytes());
            }
            writer.write_all(&header).map_err(io)?;
            let label = u32::from_le_bytes(header[8..12].try_into().unwrap());
            let group_type = u32::from_le_bytes(header[12..16].try_into().unwrap());
            let stamped = in_stamped_cell || (group_type == CELL_CHILDREN_GROUP && cells.contains_key(&label));
            copy_region(data, writer, spool, cursor + HEADER_SIZE, cursor + size, cells, packed_date, stamped, group_sizes, records)?;
            cursor += size;
            continue;
        }
        let total = HEADER_SIZE + size;
        let form_id = u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().unwrap());
        let record = &data[cursor..cursor + total];
        if let Some(rewritten) = records.get(&cursor) {
            writer.write_all(rewritten).map_err(io)?;
        } else if &record[..4] == b"CELL" && cells.contains_key(&form_id) {
            let mut length = [0u8; 8];
            spool.read_exact(&mut length).map_err(io)?;
            let length = u64::from_le_bytes(length);
            if std::io::copy(&mut spool.take(length), writer).map_err(io)? != length {
                return Err(PrevisError::invalid("CELL stamp spool is truncated"));
            }
        } else if in_stamped_cell {
            let mut header = [0u8; HEADER_SIZE];
            header.copy_from_slice(&record[..HEADER_SIZE]);
            date_version_control(&mut header, packed_date);
            writer.write_all(&header).map_err(io)?;
            writer.write_all(&record[HEADER_SIZE..]).map_err(io)?;
        } else {
            writer.write_all(record).map_err(io)?;
        }
        cursor += total;
    }
    Ok(())
}

#[cfg(test)]
fn copy_region_legacy<W: Write + Seek>(
    plugin: &Plugin,
    writer: &mut W,
    start: usize,
    end: usize,
    cells: &FxHashMap<u32, CellMetadata>,
    packed_date: u16,
    in_stamped_cell: bool,
    patched: &mut usize,
) -> Result<u64> {
    let data = plugin.bytes();
    let io = |e| PrevisError::io("write plugin", e);
    let mut written = 0u64;
    let mut cursor = start;
    while cursor < end {
        let size = u32::from_le_bytes(data[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
        if &data[cursor..cursor + 4] == b"GRUP" {
            let header_position = writer.stream_position().map_err(io)?;
            writer.write_all(&data[cursor..cursor + HEADER_SIZE]).map_err(io)?;
            let label = u32::from_le_bytes(data[cursor + 8..cursor + 12].try_into().unwrap());
            let group_type = u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().unwrap());
            let stamped = in_stamped_cell || (group_type == CELL_CHILDREN_GROUP && cells.contains_key(&label));
            let children =
                copy_region_legacy(plugin, writer, cursor + HEADER_SIZE, cursor + size, cells, packed_date, stamped, patched)?;
            let total = HEADER_SIZE as u64 + children;
            if total != size as u64 {
                let resume = writer.stream_position().map_err(io)?;
                writer.seek(SeekFrom::Start(header_position + 4)).map_err(io)?;
                writer.write_all(&(total as u32).to_le_bytes()).map_err(io)?;
                writer.seek(SeekFrom::Start(resume)).map_err(io)?;
            }
            written += total;
            cursor += size;
            continue;
        }
        let total = HEADER_SIZE + size;
        let form_id = u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().unwrap());
        let record = &data[cursor..cursor + total];
        match cells.get(&form_id).filter(|_| &data[cursor..cursor + 4] == b"CELL") {
            Some(metadata) => {
                let reference = plugin
                    .record(form_id)
                    .ok_or_else(|| PrevisError::invalid(format!("CELL {form_id:08X} is not indexed")))?;
                let decoded = plugin.subrecords_at(&reference)?;
                let mut replacement = patch_cell_record(record, decoded.raw(), metadata, packed_date)?;
                date_version_control(&mut replacement, packed_date);
                writer.write_all(&replacement).map_err(io)?;
                written += replacement.len() as u64;
                *patched += 1;
            }
            None if in_stamped_cell => {
                let mut header = [0u8; HEADER_SIZE];
                header.copy_from_slice(&record[..HEADER_SIZE]);
                date_version_control(&mut header, packed_date);
                writer.write_all(&header).map_err(io)?;
                writer.write_all(&record[HEADER_SIZE..]).map_err(io)?;
                written += total as u64;
            }
            None => {
                writer.write_all(record).map_err(io)?;
                written += total as u64;
            }
        }
        cursor += total;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(subrecords: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut payload = Vec::new();
        for (signature, data) in subrecords {
            encode_subrecord(&mut payload, signature, data);
        }
        let mut out = b"CELL".to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&0x0100_0800u32.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn version_control_dates_never_postdate_the_stamp() {
        let date = pack_generation_date(2026, 9, 24).unwrap();
        let mut undated = [0u8; HEADER_SIZE];
        undated[18] = 0x2A;
        date_version_control(&mut undated, date);
        assert_eq!(u16::from_le_bytes([undated[16], undated[17]]), date);
        assert_eq!(undated[18], 0x2A, "user ids in the upper half are kept");

        let older = pack_generation_date(2016, 5, 24).unwrap();
        let mut retail = [0u8; HEADER_SIZE];
        retail[16..18].copy_from_slice(&older.to_le_bytes());
        date_version_control(&mut retail, date);
        assert_eq!(u16::from_le_bytes([retail[16], retail[17]]), older);
    }

    #[test]
    fn previs_metadata_is_inserted_after_data_and_xpri_appended() {
        let source = record(&[(b"EDID", b"C\0"), (b"DATA", &[0, 0]), (b"XCLC", &[0; 12]), (b"VISI", &[9, 9])]);
        let metadata = CellMetadata {
            previs: true,
            root_visibility_cell: Some(0x0100_0800),
            previs_reference_ids: vec![0x0100_0801],
            ..CellMetadata::default()
        };
        let patched = patch_cell_record(&source, &source[HEADER_SIZE..], &metadata, 0x3536).unwrap();
        let signatures: Vec<[u8; 4]> = SubrecordIter::new(&patched[HEADER_SIZE..]).map(|(s, _)| s).collect();
        assert_eq!(signatures, [*b"EDID", *b"DATA", *b"VISI", *b"RVIS", *b"XCLC", *b"XPRI"]);
    }

    #[test]
    fn previs_xcri_pairs_follow_mesh_order() {
        let xcri = Xcri {
            mesh_ids: vec![2, 1],
            reference_mesh_pairs: vec![(10, 1), (12, 2), (11, 2)],
        };
        assert_eq!(xcri.normalized_for_previs().reference_mesh_pairs, vec![(11, 2), (12, 2), (10, 1)]);
    }

    #[test]
    fn grafted_stamps_match_the_stamped_plugin() {
        fn group(kind: u32, label: u32, body: &[u8]) -> Vec<u8> {
            let mut bytes = b"GRUP".to_vec();
            bytes.extend_from_slice(&((HEADER_SIZE + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(&label.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(body);
            bytes
        }
        fn plugin_bytes(with_reference: bool) -> Vec<u8> {
            let mut cell = record(&[(b"DATA", &[1, 0])]);
            cell[12..16].copy_from_slice(&0x800u32.to_le_bytes());
            if with_reference {
                let mut child = record(&[(b"NAME", &[1, 2, 3, 4])]);
                child[..4].copy_from_slice(b"REFR");
                child[12..16].copy_from_slice(&0x801u32.to_le_bytes());
                cell.extend(group(6, 0x800, &group(9, 0x800, &child)));
            }
            let mut bytes = record(&[(b"HEDR", &[0; 12])]);
            bytes[..4].copy_from_slice(b"TES4");
            bytes[12..16].fill(0);
            bytes.extend(group(0, u32::from_le_bytes(*b"CELL"), &group(2, 0, &group(3, 0, &cell))));
            bytes
        }
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("Fresh.esp");
        std::fs::write(&fresh, plugin_bytes(true)).unwrap();
        let metadata = CellMetadata {
            previs: true,
            precombine: true,
            root_visibility_cell: Some(0x800),
            previs_reference_ids: vec![0x801],
            xcri: Some(Xcri { mesh_ids: vec![5], reference_mesh_pairs: vec![(0x801, 5)] }),
        };
        let stamped = dir.path().join("Stamped.esp");
        let date = pack_generation_date(2026, 10, 1).unwrap();
        write_patched_plugin(&Plugin::open(&fresh).unwrap(), &stamped, &FxHashMap::from_iter([(0x800, metadata)]), date).unwrap();

        let grafted = dir.path().join("Grafted.esp");
        let count = graft_stamps(&Plugin::open(&stamped).unwrap(), &Plugin::open(&fresh).unwrap(), &grafted).unwrap();
        assert_eq!(count, 1);
        assert_eq!(source_vfs::read(&grafted).unwrap(), source_vfs::read(&stamped).unwrap());
        let stamps = graft_patch(&Plugin::open(&stamped).unwrap(), &Plugin::open(&fresh).unwrap()).unwrap();
        let fresh_plugin = Plugin::open(&fresh).unwrap();
        let stamped_plugin = Plugin::open(&stamped).unwrap();
        let records = stamps.records(&fresh_plugin).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0], (0x800, stamped_plugin.raw_record(&stamped_plugin.record(0x800).unwrap()).to_vec()));

        let without_reference = dir.path().join("Moved.esp");
        std::fs::write(&without_reference, plugin_bytes(false)).unwrap();
        let error = graft_stamps(&Plugin::open(&stamped).unwrap(), &Plugin::open(&without_reference).unwrap(), &dir.path().join("Out.esp"));
        assert!(error.unwrap_err().to_string().contains("00000801"));
        assert!(graft_stamps(&Plugin::open(&fresh).unwrap(), &Plugin::open(&fresh).unwrap(), &dir.path().join("None.esp")).is_err());
    }

    #[test]
    fn placed_geometry_changes_find_each_way_stamps_go_stale() {
        const STAT: u32 = 0x810;
        const ACTOR: u32 = 0x820;
        fn item(signature: &[u8; 4], form_id: u32, flags: u32, fields: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
            let mut out = record(fields);
            out[..4].copy_from_slice(signature);
            out[8..12].copy_from_slice(&flags.to_le_bytes());
            out[12..16].copy_from_slice(&form_id.to_le_bytes());
            out
        }
        fn group(kind: u32, label: u32, body: &[u8]) -> Vec<u8> {
            let mut bytes = b"GRUP".to_vec();
            bytes.extend_from_slice(&((HEADER_SIZE + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(&label.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(body);
            bytes
        }
        fn reference(form_id: u32, base: u32, x: u8) -> Vec<u8> {
            item(b"REFR", form_id, 0, &[(b"NAME", &base.to_le_bytes()), (b"DATA", &[x; 24])])
        }
        struct Build<'a> { refs: &'a [Vec<u8>], model: &'a [u8], heights: &'a [u8] }
        fn write(dir: &Path, name: &str, build: Build) -> Plugin {
            let header = { let mut h = record(&[(b"HEDR", &[0; 12])]); h[..4].copy_from_slice(b"TES4"); h[12..16].fill(0); h };
            let stats = group(0, u32::from_le_bytes(*b"STAT"), &item(b"STAT", STAT, 0, &[(b"MODL", build.model)]));
            let mut temporary = item(b"LAND", 0x830, 0, &[(b"VHGT", build.heights)]);
            temporary.extend(build.refs.concat());
            let mut cell = item(b"CELL", 0x800, 0, &[(b"DATA", &[1, 0])]);
            cell.extend(group(6, 0x800, &group(9, 0x800, &temporary)));
            let cells = group(0, u32::from_le_bytes(*b"CELL"), &group(2, 0, &group(3, 0, &cell)));
            let path = dir.join(name);
            std::fs::write(&path, [header, stats, cells].concat()).unwrap();
            Plugin::open(&path).unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let base_refs = [reference(0x801, STAT, 1)];
        let previous = write(dir.path(), "Previous.esp", Build { refs: &base_refs, model: b"a.nif\0", heights: &[1, 2] });
        let stamps = CellStamps {
            cells: FxHashMap::from_iter([(0x800, CellMetadata { precombine: true, xcri: Some(Xcri { mesh_ids: vec![5], reference_mesh_pairs: vec![(0x801, 5)] }), ..CellMetadata::default() })]),
            date: 1,
        };
        let changes = |name: &str, build: Build| placed_geometry_changes(&previous, &write(dir.path(), name, build), &stamps).unwrap();

        assert_eq!(changes("Same.esp", Build { refs: &base_refs, model: b"a.nif\0", heights: &[1, 2] }), Vec::<String>::new());
        let with_actor = [reference(0x801, STAT, 1), item(b"ACHR", 0x821, 0, &[(b"NAME", &ACTOR.to_le_bytes()), (b"DATA", &[9; 24])])];
        assert!(changes("Actor.esp", Build { refs: &with_actor, model: b"a.nif\0", heights: &[1, 2] }).is_empty(), "a new actor is not geometry");

        let moved = changes("Moved.esp", Build { refs: &[reference(0x801, STAT, 2)], model: b"a.nif\0", heights: &[1, 2] });
        assert_eq!(moved, ["CELL 00000800: reference 00000801 moved or re-based"]);
        let removed = changes("Removed.esp", Build { refs: &[], model: b"a.nif\0", heights: &[1, 2] });
        assert_eq!(removed, ["CELL 00000800: reference 00000801 removed"]);
        let added = changes("Added.esp", Build { refs: &[reference(0x801, STAT, 1), reference(0x802, STAT, 3)], model: b"a.nif\0", heights: &[1, 2] });
        assert_eq!(added, ["CELL 00000800: reference 00000802 added"]);
        let model = changes("Model.esp", Build { refs: &base_refs, model: b"b.nif\0", heights: &[1, 2] });
        assert_eq!(model, ["base 00000810: model changed"]);
        let land = changes("Land.esp", Build { refs: &base_refs, model: b"a.nif\0", heights: &[3, 2] });
        assert_eq!(land, ["CELL 00000800: land heights changed"]);
    }

    #[test]
    fn sequential_stamps_match_legacy_nested_groups_and_compression() {
        fn group(kind: u32, label: u32, body: &[u8]) -> Vec<u8> {
            let mut bytes = b"GRUP".to_vec();
            bytes.extend_from_slice(&((HEADER_SIZE + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(&label.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(body);
            bytes
        }
        for compressed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut cell = record(&[(b"DATA", &[1, 0]), (b"XPRI", &[7; 80])]);
            cell[12..16].copy_from_slice(&0x800u32.to_le_bytes());
            if compressed {
                let mut payload = (cell.len() as u32 - HEADER_SIZE as u32).to_le_bytes().to_vec();
                let mut compressor = flate2::write::ZlibEncoder::new(&mut payload, flate2::Compression::default());
                compressor.write_all(&cell[HEADER_SIZE..]).unwrap();
                compressor.finish().unwrap();
                cell.truncate(HEADER_SIZE);
                cell[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                cell[8..12].copy_from_slice(&COMPRESSED_FLAG.to_le_bytes());
                cell.extend(payload);
            }
            let mut child = record(&[(b"NAME", &[1, 2, 3, 4])]);
            child[..4].copy_from_slice(b"REFR");
            child[12..16].copy_from_slice(&0x801u32.to_le_bytes());
            let children = group(6, 0x800, &group(9, 0x800, &child));
            cell.extend(children);
            let mut bytes = record(&[(b"HEDR", &[0; 12])]);
            bytes[..4].copy_from_slice(b"TES4");
            bytes[12..16].fill(0);
            let header_size = bytes.len();
            bytes.extend(group(0, u32::from_le_bytes(*b"CELL"), &group(2, 0, &group(3, 0, &cell))));
            let input = dir.path().join("Input.esp");
            std::fs::write(&input, &bytes).unwrap();
            let plugin = Plugin::open(&input).unwrap();
            for metadata in [CellMetadata::default(), CellMetadata { previs: true, previs_reference_ids: vec![0x801; 40000], ..CellMetadata::default() }] {
                let cells = FxHashMap::from_iter([(0x800, metadata)]);
                let mut expected = std::io::Cursor::new(bytes[..header_size].to_vec());
                expected.set_position(header_size as u64);
                let mut count = 0;
                copy_region_legacy(&plugin, &mut expected, header_size, bytes.len(), &cells, 0x3548, false, &mut count).unwrap();
                let output = dir.path().join("Output.esp");
                assert_eq!(write_patched_plugin(&plugin, &output, &cells, 0x3548).unwrap(), count);
                assert_eq!(source_vfs::read(&output).unwrap(), expected.into_inner());
                let parsed = Plugin::open(&output).unwrap();
                assert!(parsed.record(0x800).is_some());
                assert!(parsed.record(0x801).is_some());
            }
            let missing = FxHashMap::from_iter([(0x802, CellMetadata::default())]);
            assert!(write_patched_plugin(&plugin, &dir.path().join("Missing.esp"), &missing, 0x3548).is_err());
        }
    }

    #[test]
    fn cell_offsets_follow_a_grown_stamp_in_xxxx_framed_tables() {
        fn item(signature: &[u8; 4], form_id: u32, flags: u32, payload: &[u8]) -> Vec<u8> {
            let mut bytes = signature.to_vec();
            bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&flags.to_le_bytes());
            bytes.extend_from_slice(&form_id.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(payload);
            bytes
        }
        fn group(kind: u32, label: u32, body: &[u8]) -> Vec<u8> {
            let mut bytes = b"GRUP".to_vec();
            bytes.extend_from_slice(&((HEADER_SIZE + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(&label.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(body);
            bytes
        }
        fn subrecords(list: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
            let mut payload = Vec::new();
            for (signature, data) in list {
                encode_subrecord(&mut payload, signature, data);
            }
            payload
        }
        fn words(data: &[u8]) -> Vec<u32> {
            data.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
        }
        let u32_at = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let cell = |form_id: u32, x: i32, y: i32| {
            let xclc = [x.to_le_bytes(), y.to_le_bytes(), [0; 4]].concat();
            item(b"CELL", form_id, 0, &subrecords(&[(b"DATA", &[2, 0]), (b"XCLC", &xclc)]))
        };
        // 129x129 grid: 66564-byte tables need XXXX framing.
        let bound = |cells: f32| [(cells * 4096.0).to_le_bytes(), (cells * 4096.0).to_le_bytes()].concat();
        let world = subrecords(&[(b"EDID", b"Big\0"), (b"NAM0", &bound(-64.0)), (b"NAM9", &bound(64.0)), (b"OFST", &[1; 8])]);
        let mut compressed = (world.len() as u32).to_le_bytes().to_vec();
        let mut encoder = flate2::write::ZlibEncoder::new(&mut compressed, flate2::Compression::default());
        encoder.write_all(&world).unwrap();
        encoder.finish().unwrap();
        let reference = item(b"REFR", 0x900, 0, &subrecords(&[(b"NAME", &[1, 2, 3, 4])]));
        let sub_block = [cell(0x800, 0, 0), group(6, 0x800, &group(9, 0x800, &reference)), cell(0x801, 1, 0)].concat();
        // The persistent CELL shares (0,0) but sits outside the blocks.
        let children = group(1, 0x700, &[cell(0x7FF, 0, 0), group(4, 0, &group(5, 0, &sub_block))].concat());
        let stale = subrecords(&[(b"EDID", b"Small\0"), (b"OFST", &[1; 4]), (b"CLSZ", &[1; 4])]);
        let worlds = [item(b"WRLD", 0x700, COMPRESSED_FLAG, &compressed), children, item(b"WRLD", 0x710, 0, &stale), group(1, 0x710, &cell(0x711, 0, 0))].concat();
        let mut bytes = item(b"TES4", 0, 0, &subrecords(&[(b"HEDR", &[0; 12])]));
        let header_size = bytes.len();
        bytes.extend(group(0, u32::from_le_bytes(*b"WRLD"), &worlds));
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("Input.esm");
        std::fs::write(&input, &bytes).unwrap();
        let cells = FxHashMap::from_iter([(0x800, CellMetadata { previs: true, previs_reference_ids: vec![0x900; 40000], ..CellMetadata::default() })]);
        let output = dir.path().join("Output.esm");
        let (patched, report) = write_patched_plugin_with_cell_offsets(&Plugin::open(&input).unwrap(), &output, &cells, 0x3548).unwrap();
        assert_eq!((patched, report.worldspaces_rebuilt, report.cells_indexed, report.duplicate_grid_cells), (1, 1, 2, 0));
        assert!(report.warnings.is_empty());

        let out = source_vfs::read(&output).unwrap();
        assert_eq!(u32_at(&out, header_size + 4) as usize, out.len() - header_size, "top group resized");
        let world_at = header_size + HEADER_SIZE;
        assert_eq!(&out[world_at..world_at + 4], b"WRLD");
        assert_eq!(u32_at(&out, world_at + 8) & COMPRESSED_FLAG, 0, "rebuilt WRLD is stored uncompressed");
        let world_len = HEADER_SIZE + u32_at(&out, world_at + 4) as usize;
        let payload = &out[world_at + HEADER_SIZE..world_at + world_len];
        assert!(payload.windows(4).any(|w| w == b"XXXX"));
        let fields: Vec<([u8; 4], &[u8])> = SubrecordIter::new(payload).collect();
        let signatures: Vec<[u8; 4]> = fields.iter().map(|(signature, _)| *signature).collect();
        assert_eq!(signatures, [*b"EDID", *b"NAM0", *b"NAM9", *b"OFST", *b"CLSZ"]);
        let (ofst, clsz) = (words(fields[3].1), words(fields[4].1));
        assert_eq!(ofst.len(), 129 * 129);
        for (x, form_id) in [(0usize, 0x800), (1, 0x801)] {
            let index = 64 * 129 + 64 + x;
            let at = world_at + ofst[index] as usize;
            assert_eq!((&out[at..at + 4], u32_at(&out, at + 12)), (&b"CELL"[..], form_id));
            let record = HEADER_SIZE + u32_at(&out, at + 4) as usize;
            let children = if &out[at + record..at + record + 4] == b"GRUP" { u32_at(&out, at + record + 4) as usize } else { 0 };
            assert_eq!(clsz[index] as usize, record + children + 24);
        }
        assert_eq!(ofst.iter().filter(|&&offset| offset != 0).count(), 2);

        let small_at = world_at + world_len + u32_at(&out, world_at + world_len + 4) as usize;
        assert_eq!((&out[small_at..small_at + 4], u32_at(&out, small_at + 12)), (&b"WRLD"[..], 0x710));
        let small = &out[small_at + HEADER_SIZE..small_at + HEADER_SIZE + u32_at(&out, small_at + 4) as usize];
        assert_eq!(small, subrecords(&[(b"EDID", b"Small\0")]), "a world without blocks sheds stale tables");
        assert!(Plugin::open(&output).unwrap().record(0x801).is_some());
    }
}
