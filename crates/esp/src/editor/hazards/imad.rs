use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

const FIXED_RUNTIME: [(&str, usize); 12] = [
    ("TNAM", 20),
    ("NAM3", 20),
    ("RNAM", 8),
    ("SNAM", 8),
    ("UNAM", 8),
    ("NAM1", 8),
    ("NAM2", 8),
    ("WNAM", 8),
    ("XNAM", 8),
    ("YNAM", 8),
    ("NAM5", 8),
    ("NAM6", 8),
];
const DNAM_ONLY: [(&str, usize); 3] = [("BNAM", 8), ("VNAM", 8), ("NAM4", 8)];

fn runtime_arrays() -> Vec<(String, usize)> {
    FIXED_RUNTIME
        .iter()
        .map(|(sig, stride)| ((*sig).to_owned(), *stride))
        .chain((0x00u8..0x15).chain(0x40..0x55).map(|c| (format!("{}IAD", c as char), 8)))
        .collect()
}

fn dnam_count_offset(sig: &str) -> usize {
    if let Some(c) = sig.strip_suffix("IAD").and_then(|p| p.chars().next()).map(|c| c as usize) {
        return if c < 0x15 { 8 + c * 8 } else { 12 + (c - 0x40) * 8 };
    }
    match sig {
        "TNAM" => 176,
        "BNAM" => 180,
        "VNAM" => 184,
        "RNAM" => 188,
        "SNAM" => 192,
        "UNAM" => 196,
        "WNAM" => 212,
        "XNAM" => 216,
        "YNAM" => 220,
        "NAM1" => 228,
        "NAM2" => 232,
        "NAM3" => 236,
        "NAM4" => 240,
        "NAM5" => 244,
        _ => 248,
    }
}

fn display_signature(sig: &str) -> String {
    sig.chars()
        .map(|c| if c.is_control() { format!("\\x{:02X}", c as u32) } else { c.to_string() })
        .collect()
}

pub(super) fn scan_imad_runtime_arrays(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let label = record_label("IMAD", record);
    for (sig, stride) in runtime_arrays() {
        let display = display_signature(&sig);
        let mut rows = record.subrecords_of(&sig).peekable();
        if rows.peek().is_none() {
            report.hazards.push(loader_hazard(
                plugin_name,
                record,
                "IMAD",
                Some(&sig),
                "fo4-loader-missing-imad-runtime-data",
                format!("IMAD.{display}"),
                format!("{label} is missing {display}; FO4 requires every fixed-stride image-space runtime array"),
            ));
            continue;
        }
        for row in rows {
            if !row.data.is_empty() && row.data.len() % stride == 0 {
                continue;
            }
            let rule = if row.data.is_empty() {
                "fo4-loader-empty-imad-runtime-data"
            } else {
                "fo4-loader-imad-runtime-row-stride"
            };
            report.hazards.push(loader_hazard(
                plugin_name,
                record,
                "IMAD",
                Some(&sig),
                rule,
                format!("IMAD.{display}"),
                format!(
                    "{label} has {}-byte {display}; FO4 requires one or more {stride}-byte image-space runtime rows",
                    row.data.len()
                ),
            ));
        }
    }
    scan_imad_dnam_array_counts(report, plugin_name, record);
}

pub(super) fn scan_imad_dnam_array_counts(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let mut dnam_rows = record.subrecords_of("DNAM");
    let (Some(dnam), None) = (dnam_rows.next(), dnam_rows.next()) else { return };
    let dnam = &dnam.data;
    let label = record_label("IMAD", record);
    let counted = runtime_arrays()
        .into_iter()
        .chain(DNAM_ONLY.iter().map(|(sig, stride)| ((*sig).to_owned(), *stride)));
    for (sig, stride) in counted {
        let offset = dnam_count_offset(&sig);
        if dnam.len() < offset + 4 {
            continue;
        }
        let payloads: Vec<&[u8]> = record.subrecords_of(&sig).map(|s| s.data.as_slice()).collect();
        if payloads.is_empty() || payloads.iter().any(|p| p.is_empty() || p.len() % stride != 0) {
            continue;
        }
        let expected = u32::from_le_bytes(dnam[offset..offset + 4].try_into().expect("4 bytes")) as usize;
        let actual: usize = payloads.iter().map(|p| p.len() / stride).sum();
        if expected == actual {
            continue;
        }
        let display = display_signature(&sig);
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            "IMAD",
            Some(&sig),
            "fo4-loader-imad-dnam-array-count-mismatch",
            format!("IMAD.{display}"),
            format!(
                "{label} {display} DNAM count is {expected} but the array has {actual} rows; FO4 allocates from DNAM before reading the fixed-stride payload"
            ),
        ));
    }
}
