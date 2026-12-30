//! The game drops a cell's merged scenery and previs when a merged reference or the ground has a change date of 0, which
//! is what a hand-authored override carries. An override that looks the same as its master keeps the master's date.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::Path;

use crate::error::{EspError, EspResult};
use crate::plugin_runtime::remap_record_bytes;
use crate::xcri;

const HEADER: usize = 24;
const DATE: std::ops::Range<usize> = 16..20;
const DELETED: u32 = 0x20;
const PERSISTENT: u32 = 0x400;
const INITIALLY_DISABLED: u32 = 0x800;
const COMPRESSED: u32 = 0x0004_0000;

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn raw_record(data: &[u8], at: usize) -> Option<&[u8]> {
    data.get(at..at.checked_add(HEADER)?.checked_add(u32_at(data, at + 4)? as usize)?)
}

/// Every record of a plugin in file order, with the last CELL before it; `visit` returns whether to go on.
fn walk<'a>(data: &'a [u8], mut visit: impl FnMut(usize, &'a [u8], Option<&'a [u8]>) -> bool) {
    let (mut at, mut cell) = (0, None);
    while at + HEADER <= data.len() {
        if &data[at..at + 4] == b"GRUP" {
            let top_level = u32_at(data, at + 12) == Some(0);
            let size = u32_at(data, at + 4).unwrap_or(0) as usize;
            let holds_cells = matches!(&data[at + 8..at + 12], b"CELL" | b"WRLD");
            at += if top_level && !holds_cells { size.max(HEADER) } else { HEADER };
            continue;
        }
        let Some(record) = raw_record(data, at) else { return };
        if &record[..4] == b"CELL" {
            cell = Some(record);
        }
        if !visit(at, record, cell) {
            return;
        }
        at += record.len();
    }
}

fn payload(record: &[u8]) -> Option<Cow<'_, [u8]>> {
    let body = &record[HEADER..];
    if u32_at(record, 8)? & COMPRESSED == 0 {
        return Some(Cow::Borrowed(body));
    }
    let mut plain = Vec::new();
    flate2::read::ZlibDecoder::new(body.get(4..)?).read_to_end(&mut plain).ok()?;
    Some(Cow::Owned(plain))
}

fn fields(record: &[u8]) -> Option<Vec<([u8; 4], Vec<u8>)>> {
    let data = payload(record)?;
    let (mut at, mut long, mut out) = (0, None, Vec::new());
    while at < data.len() {
        let signature: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
        let short = u16::from_le_bytes(data.get(at + 4..at + 6)?.try_into().ok()?) as usize;
        let value = data.get(at + 6..at + 6 + long.take().unwrap_or(short))?;
        at += 6 + value.len();
        if &signature == b"XXXX" {
            long = Some(u32_at(value, 0)? as usize);
        } else {
            out.push((signature, value.to_vec()));
        }
    }
    Some(out)
}

fn masters_of(data: &[u8]) -> Option<Vec<String>> {
    let header = fields(raw_record(data, 0)?)?;
    Some(
        header
            .into_iter()
            .filter(|(signature, _)| signature == b"MAST")
            .map(|(_, name)| String::from_utf8_lossy(name.split(|&b| b == 0).next().unwrap_or_default()).into_owned())
            .collect(),
    )
}

/// Whether two placements of one reference look the same in the game. `master` already uses the override's form ids.
fn reference_looks_the_same(master: &[u8], edited: &[u8]) -> Option<bool> {
    const VISIBLE_FLAGS: u32 = DELETED | INITIALLY_DISABLED | PERSISTENT;
    if (u32_at(master, 8)? ^ u32_at(edited, 8)?) & VISIBLE_FLAGS != 0 {
        return Some(false);
    }
    let (master, edited) = (fields(master)?, fields(edited)?);
    fn all<'a>(fields: &'a [([u8; 4], Vec<u8>)], wanted: &[u8; 4]) -> Vec<&'a [u8]> {
        fields.iter().filter(|(signature, _)| signature == wanted).map(|(_, value)| value.as_slice()).collect()
    }
    let numbers = |fields: &[([u8; 4], Vec<u8>)], wanted: &[u8; 4]| -> Vec<f32> {
        let first = all(fields, wanted).into_iter().next().unwrap_or_default();
        first.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
    };
    let close = |a: &[f32], b: &[f32], tolerance: f32| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() <= tolerance);
    let (from, to) = (numbers(&master, b"DATA"), numbers(&edited, b"DATA"));
    if from.len() != 6 || to.len() != 6 || !close(&from[..3], &to[..3], 0.1) || !close(&from[3..], &to[3..], 0.001) {
        return Some(false);
    }
    let scale = |fields: &[([u8; 4], Vec<u8>)]| numbers(fields, b"XSCL").first().copied().unwrap_or(1.0);
    if (scale(&master) - scale(&edited)).abs() > 0.0001 {
        return Some(false);
    }
    let exact = [b"NAME", b"XMSP", b"VMAD", b"XESP", b"XATR", b"XEMI", b"XLRT", b"XPRM", b"XLKR"];
    Some(exact.iter().all(|signature| all(&master, signature) == all(&edited, signature)))
}

fn ground_looks_the_same(master: &[u8], edited: &[u8]) -> Option<bool> {
    let heights = |record| Some(fields(record)?.into_iter().find(|(signature, _)| signature == b"VHGT").map(|(_, value)| value));
    Some(heights(master)? == heights(edited)?)
}

/// Whether the cell's merged scenery was built from this record.
fn merged_from(cell: Option<&[u8]>, record: &[u8]) -> bool {
    let Some(value) = cell.and_then(fields).and_then(|f| f.into_iter().find(|(signature, _)| signature == b"XCRI")) else { return false };
    let Some(table) = xcri::decode_fo4(&value.1) else { return false };
    let id = u32_at(record, 12);
    !table.meshes.is_empty() && (&record[..4] == b"LAND" || table.references.iter().any(|row| Some(row.reference) == id))
}

/// Gives every undated CELL, LAND and REFR override in `output` that looks like its master the master's date. Returns
/// one warning per cell whose merged scenery the remaining edits make the game drop.
pub(crate) fn keep_master_dates(output: &Path, data_folder: &Path) -> EspResult<Vec<String>> {
    let io = |path: &Path, err: std::io::Error| EspError::io(format!("{}: {err}", path.display()));
    let mut data = source_vfs::read(output).map_err(|err| io(output, err))?;
    let Some(masters) = masters_of(&data) else { return Ok(Vec::new()) };
    let name = output.file_name().unwrap_or_default().to_string_lossy().into_owned();

    let mut undated: BTreeMap<u32, usize> = BTreeMap::new();
    walk(&data, |at, record, _| {
        let id = u32_at(record, 12).unwrap_or(0);
        let ours = matches!(&record[..4], b"CELL" | b"LAND" | b"REFR") && (id >> 24) < masters.len() as u32;
        if ours && record[16..18] == [0, 0] {
            undated.insert(id, at);
        }
        true
    });

    let mut dates: Vec<(usize, [u8; 4])> = Vec::new();
    let mut dropped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for master_name in masters.iter().rev() {
        if undated.is_empty() {
            break;
        }
        let path = data_folder.join(master_name);
        #[expect(clippy::disallowed_methods, reason = "memory-mapped plugin: needs a real file")]
        let Ok(file) = fs::File::open(&path) else { continue };
        // SAFETY: the map is read-only and dropped before this returns; nothing in the build writes a master.
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|err| io(&path, err))?;
        let Some(its_masters) = masters_of(&map) else { continue };
        let mut wanted: HashMap<u32, (u32, usize)> = HashMap::new();
        for (&id, &at) in &undated {
            let owner = &masters[(id >> 24) as usize];
            let index = if owner.eq_ignore_ascii_case(master_name) {
                Some(its_masters.len())
            } else {
                its_masters.iter().position(|m| m.eq_ignore_ascii_case(owner))
            };
            if let Some(index) = index {
                wanted.insert(((index as u32) << 24) | (id & 0x00FF_FFFF), (id, at));
            }
        }
        walk(&map, |_, record, cell| {
            let Some((id, at)) = u32_at(record, 12).and_then(|id| wanted.remove(&id)) else { return !wanted.is_empty() };
            undated.remove(&id);
            let edited = raw_record(&data, at).unwrap_or_default();
            let same = match &record[..4] {
                signature if signature != &edited[..4] => return !wanted.is_empty(),
                b"CELL" => true,
                b"LAND" => ground_looks_the_same(record, edited).unwrap_or(false),
                _ => remap_record_bytes(record, "fo4", &its_masters, master_name, &masters, &name)
                    .ok()
                    .and_then(|record| reference_looks_the_same(&record, edited))
                    .unwrap_or(false),
            };
            if same {
                dates.push((at, record[DATE].try_into().unwrap()));
            } else if merged_from(cell, record) {
                let cell = cell.and_then(|c| u32_at(c, 12)).unwrap_or(0);
                let what = if &record[..4] == b"LAND" { "the ground".to_string() } else { format!("{:06X}", id & 0x00FF_FFFF) };
                dropped.entry(format!("{:06X} of {master_name}", cell & 0x00FF_FFFF)).or_default().push(what);
            }
            !wanted.is_empty()
        });
    }
    if !dates.is_empty() {
        for (at, date) in dates {
            data[at..][DATE].copy_from_slice(&date);
        }
        fs::write(output, &data).map_err(|err| io(output, err))?;
    }
    Ok(dropped
        .into_iter()
        .map(|(cell, edits)| {
            format!(
                "Warning: cell {cell} loses its merged scenery and previs in the game because {} changed; \
                 `modkit previs build --plugin {name}` rebuilds them",
                edits.join(", ")
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 0x0001_2345;

    fn field(signature: &[u8; 4], value: &[u8]) -> Vec<u8> {
        [signature.as_slice(), &(value.len() as u16).to_le_bytes(), value].concat()
    }

    fn record(signature: &[u8; 4], id: u32, date: u32, body: &[u8]) -> Vec<u8> {
        let words = [body.len() as u32, 0, id, date, 131].map(u32::to_le_bytes).concat();
        [signature.as_slice(), &words, body].concat()
    }

    fn group(label: u32, kind: u32, body: &[u8]) -> Vec<u8> {
        let words = [(HEADER + body.len()) as u32, label, kind, 0, 0].map(u32::to_le_bytes).concat();
        [b"GRUP".as_slice(), &words, body].concat()
    }

    fn reference(id: u32, date: u32, x: f32) -> Vec<u8> {
        let place = [x, 0.0, 0.0, 0.0, 0.0, 0.0].map(f32::to_le_bytes).concat();
        record(b"REFR", id, date, &[field(b"NAME", &0x900u32.to_le_bytes()), field(b"DATA", &place)].concat())
    }

    fn plugin(masters: &[&str], cell: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
        let header: Vec<u8> = std::iter::once(field(b"HEDR", &[0; 12]))
            .chain(masters.iter().map(|m| field(b"MAST", format!("{m}\0").as_bytes())))
            .flatten()
            .collect();
        let inside = group(0x800, 6, &group(0x800, 9, &children.concat()));
        let block = group(0, 2, &group(0, 3, &[cell, &inside].concat()));
        [record(b"TES4", 0, 0, &header), group(u32::from_le_bytes(*b"CELL"), 0, &block)].concat()
    }

    fn dates(path: &Path) -> BTreeMap<u32, u32> {
        let data = fs::read(path).unwrap();
        let mut out = BTreeMap::new();
        walk(&data, |_, record, _| {
            out.insert(u32_at(record, 12).unwrap(), u32_at(record, 16).unwrap());
            true
        });
        out.remove(&0);
        out
    }

    #[test]
    fn an_override_that_looks_the_same_keeps_the_masters_date() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [1u32, 6, 0xAAAA, 0x801, 0xAAAA, 0x802, 0xAAAA, 0x804, 0xAAAA].map(u32::to_le_bytes).concat();
        let cell = record(b"CELL", 0x800, DAY, &[field(b"DATA", &[1, 0]), field(b"XCRI", &rows)].concat());
        let children = [reference(0x801, DAY, 5.0), reference(0x802, DAY, 5.0), reference(0x803, DAY, 5.0), reference(0x804, DAY, 5.0)];
        fs::write(dir.path().join("Fallout4.esm"), plugin(&[], &cell, &children)).unwrap();

        let output = dir.path().join("Mod.esp");
        let cell = record(b"CELL", 0x800, 0, &field(b"DATA", &[1, 0]));
        let edits = [
            reference(0x801, 0, 5.01),
            reference(0x802, 0, 90.0),
            reference(0x803, 0, 90.0),
            reference(0x804, 7, 90.0),
            reference(0x0100_0900, 0, 1.0),
        ];
        fs::write(&output, plugin(&["Fallout4.esm"], &cell, &edits)).unwrap();
        let warnings = keep_master_dates(&output, dir.path()).unwrap();
        assert_eq!(dates(&output), BTreeMap::from([(0x800, DAY), (0x801, DAY), (0x802, 0), (0x803, 0), (0x804, 7), (0x0100_0900, 0)]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("000800 of Fallout4.esm") && warnings[0].contains("000802 changed"), "only a merged one counts: {warnings:?}");
    }
}
