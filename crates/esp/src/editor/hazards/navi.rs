#![allow(dead_code)] // not yet called by the hazard driver
use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

const NAVI_VERSION: u32 = 15;
const NAVI_LEGACY_FALLOUT_VERSION: u32 = 11;
const CANONICAL_NAVI_FORM_ID: u32 = 0x0000_0FF1;
pub(super) const PATHING_CELL_CRC_HASH: u32 = 0xA5E9_A03C;

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().expect("4 bytes"))
}

/// Returns the shape error, or the offset of the pathing tail.
fn nvmi_layout(data: &[u8]) -> Result<usize, String> {
    if data.len() < 49 {
        return Err(format!("payload is {} bytes; FO4 NVMI requires at least 49", data.len()));
    }
    let len = data.len();
    let mut offset = 24;
    for (label, row_size) in [("edge links", 4), ("preferred edge links", 4), ("door links", 8)] {
        if offset + 4 > len {
            return Err(format!("missing {label} count at offset {offset}"));
        }
        let count = u32_at(data, offset) as usize;
        offset += 4;
        let end = offset + count * row_size;
        if end > len {
            return Err(format!(
                "{label} rows exceed payload: offset={offset} count={count} row_size={row_size} len={len}"
            ));
        }
        offset = end;
    }
    if offset >= len {
        return Err("missing island-data selector".to_owned());
    }
    let has_island_data = data[offset];
    offset += 1;
    if has_island_data > 1 {
        return Err(format!("island-data selector is {has_island_data}; FO4 requires 0 or 1"));
    }
    if has_island_data == 1 {
        if offset + 24 > len {
            return Err("island bounds exceed payload".to_owned());
        }
        offset += 24;
        for (label, row_size) in [("island triangles", 6), ("island vertices", 12)] {
            if offset + 4 > len {
                return Err(format!("missing {label} count at offset {offset}"));
            }
            let count = u32_at(data, offset) as usize;
            offset += 4;
            let end = offset + count * row_size;
            if end > len {
                return Err(format!(
                    "{label} rows exceed payload: offset={offset} count={count} row_size={row_size} len={len}"
                ));
            }
            offset = end;
        }
    }
    let expected_end = offset + 12;
    if expected_end != len {
        return Err(format!("pathing tail ends at {expected_end}, but payload length is {len}"));
    }
    Ok(offset)
}

pub(super) fn scan_navi_target_shape(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
) {
    let label = record_label("NAVI", record);
    let mut add = |sub: Option<&str>, rule: &str, path: String, message: String| {
        report.hazards.push(loader_hazard(plugin_name, record, "NAVI", sub, rule, path, message));
    };

    if record.form_id() != Some(CANONICAL_NAVI_FORM_ID) {
        let text = record.form_id().map_or("unknown".to_owned(), |id| format!("{id:08X}"));
        add(
            None,
            "fo4-loader-navi-record-formid",
            "NAVI".to_owned(),
            format!(
                "{label} uses raw FormID {text}; FO4 requires the canonical NavMeshInfoMap override {CANONICAL_NAVI_FORM_ID:08X}"
            ),
        );
    }

    let nver: Vec<_> = record.subrecords_of("NVER").collect();
    if nver.len() != 1 {
        add(
            Some("NVER"),
            "fo4-loader-navi-nver-count",
            "NAVI.NVER".to_owned(),
            format!("{label} has {} NVER subrecords; FO4 requires exactly one target NVER=15", nver.len()),
        );
    }
    for (occurrence, sub) in nver.iter().enumerate() {
        let path = format!("NAVI.NVER[{occurrence}]");
        if sub.data.len() != 4 {
            add(
                Some("NVER"),
                "fo4-loader-navi-nver-size",
                path,
                format!("{label} has {}-byte NVER; FO4 requires a four-byte NVER=15", sub.data.len()),
            );
            continue;
        }
        let version = u32_at(&sub.data, 0);
        if version == NAVI_VERSION {
            continue;
        }
        let legacy = version == NAVI_LEGACY_FALLOUT_VERSION;
        add(
            Some("NVER"),
            if legacy { "fo4-loader-navi-legacy-nver11" } else { "fo4-loader-navi-target-version" },
            path,
            format!(
                "{label} has {}NVER={version}; FO4 requires rebuilt target NVER={NAVI_VERSION}",
                if legacy { "legacy Fallout " } else { "" }
            ),
        );
    }

    let mut crc_mismatch_count = 0;
    let mut first_crc_mismatch: Option<(usize, u32)> = None;
    for (occurrence, sub) in record.subrecords_of("NVMI").enumerate() {
        match nvmi_layout(&sub.data) {
            Ok(tail) => {
                let crc = u32_at(&sub.data, tail);
                if crc != PATHING_CELL_CRC_HASH {
                    crc_mismatch_count += 1;
                    first_crc_mismatch.get_or_insert((occurrence, crc));
                }
            }
            Err(error) => add(
                Some("NVMI"),
                "fo4-loader-navi-nvmi-shape",
                format!("NAVI.NVMI[{occurrence}]"),
                format!("{label} has an invalid target NVMI: {error}"),
            ),
        }
    }
    if let Some((occurrence, crc)) = first_crc_mismatch {
        add(
            Some("NVMI"),
            "fo4-loader-navi-pathing-cell-crc",
            format!("NAVI.NVMI[{occurrence}].PathingCellCRCHash"),
            format!(
                "{label} has {crc_mismatch_count} NVMI rows with a noncanonical PathingCell CRC; first mismatch uses {crc:08X}, but FO4 requires {PATHING_CELL_CRC_HASH:08X}"
            ),
        );
    }
}
