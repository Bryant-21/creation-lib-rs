#![allow(dead_code)] // not yet called by the hazard driver
use super::model_info::loader_hazard;
use super::navi::PATHING_CELL_CRC_HASH;
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

/// One hazard is reported for all NAVM records together, so the driver must call this
/// once with every flattened NAVM record.
pub(super) fn scan_navm_records(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    records: &[&RecordView],
) {
    let mut mismatch_count = 0;
    let mut first_mismatch: Option<(&RecordView, usize, u32)> = None;
    for &record in records {
        for (occurrence, sub) in record.subrecords_of("NVNM").enumerate() {
            if sub.data.len() >= 8 {
                let crc = u32::from_le_bytes(sub.data[4..8].try_into().expect("4 bytes"));
                if crc != PATHING_CELL_CRC_HASH {
                    mismatch_count += 1;
                    first_mismatch.get_or_insert((record, occurrence, crc));
                }
            }
        }
    }
    let Some((record, occurrence, crc)) = first_mismatch else { return };
    report.hazards.push(loader_hazard(
        plugin_name,
        record,
        "NAVM",
        Some("NVNM"),
        "fo4-loader-navm-pathing-cell-crc",
        format!("NAVM.NVNM[{occurrence}].PathingCellCRCHash"),
        format!(
            "{plugin_name} has {mismatch_count} NAVM NVNM rows with a noncanonical PathingCell CRC; first mismatch uses {crc:08X}, but FO4 requires {PATHING_CELL_CRC_HASH:08X}"
        ),
    ));
}

/// Single-record form of [`scan_navm_records`]; only equal to it for one NAVM record.
pub(super) fn scan_navm_pathing_cell_crc(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
) {
    scan_navm_records(report, plugin_name, &[record]);
}
