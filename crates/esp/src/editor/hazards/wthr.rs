// shortcut: no caller until the hazard driver lands
#![allow(dead_code)]

use super::efsh::{push_hazard, report_duplicate_subrecords};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

const ROW_SIZE: usize = 32;
const MAX_CLOUD_ROWS: usize = 32;
const DALC_ROWS: usize = 8;
const REQUIRED: [&str; 16] = [
    "LNAM", "MNAM", "NNAM", "RNAM", "QNAM", "PNAM", "JNAM", "NAM0", "NAM4", "FNAM", "DATA", "NAM1", "IMSP", "UNAM",
    "VNAM", "WNAM",
];
const EXPECTED_SIZES: [(&str, usize); 12] = [
    ("LNAM", 4),
    ("MNAM", 4),
    ("NNAM", 4),
    ("NAM0", 608),
    ("FNAM", 72),
    ("DATA", 20),
    ("NAM1", 4),
    ("IMSP", 32),
    ("UNAM", 24),
    ("VNAM", 4),
    ("WNAM", 4),
    ("WGDR", 32),
];

pub(super) fn scan_wthr_target_shape(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let label = record.label();
    for sig in REQUIRED {
        if record.subrecords_of(sig).next().is_none() {
            push_hazard(
                report,
                plugin_name,
                record,
                "fo4-loader-wthr-missing-target-subrecord".into(),
                sig,
                format!("WTHR.{sig}"),
                format!("{label} is missing required {sig}; FO4 requires the expanded target weather layout"),
            );
        }
    }
    for (sig, expected) in EXPECTED_SIZES {
        for (occurrence, sub) in record.subrecords_of(sig).enumerate() {
            if sub.data.len() != expected {
                push_hazard(
                    report,
                    plugin_name,
                    record,
                    format!("fo4-loader-wthr-{}-size", sig.to_lowercase()),
                    sig,
                    format!("WTHR.{sig}[{occurrence}]"),
                    format!("{label} has {}-byte {sig}; FO4 requires exactly {expected} bytes", sub.data.len()),
                );
            }
        }
    }
    for sig in ["RNAM", "QNAM"] {
        for (occurrence, sub) in record.subrecords_of(sig).enumerate() {
            if sub.data.is_empty() {
                push_hazard(
                    report,
                    plugin_name,
                    record,
                    format!("fo4-loader-wthr-{}-empty-rows", sig.to_lowercase()),
                    sig,
                    format!("WTHR.{sig}[{occurrence}]"),
                    format!("{label} has empty {sig}; FO4 requires one or more byte rows"),
                );
            }
        }
    }

    let (mut pnam_rows, mut jnam_rows) = (None, None);
    for sig in ["PNAM", "JNAM"] {
        for (occurrence, sub) in record.subrecords_of(sig).enumerate() {
            let len = sub.data.len();
            if len > 0 && len % ROW_SIZE == 0 {
                *(if sig == "PNAM" { &mut pnam_rows } else { &mut jnam_rows }) = Some(len / ROW_SIZE);
                continue;
            }
            push_hazard(
                report,
                plugin_name,
                record,
                format!("fo4-loader-wthr-{}-row-stride", sig.to_lowercase()),
                sig,
                format!("WTHR.{sig}[{occurrence}]"),
                format!("{label} has {len}-byte {sig}; FO4 requires one or more 32-byte rows"),
            );
        }
    }
    for (occurrence, sub) in record.subrecords_of("NAM4").enumerate() {
        let len = sub.data.len();
        if len > 0 && len % 4 == 0 {
            continue;
        }
        push_hazard(
            report,
            plugin_name,
            record,
            "fo4-loader-wthr-nam4-row-stride".into(),
            "NAM4",
            format!("WTHR.NAM4[{occurrence}]"),
            format!("{label} has {len}-byte NAM4; FO4 requires one or more four-byte cloud-layer rows"),
        );
    }
    if let Some(rows) = pnam_rows.filter(|rows| !(1..=MAX_CLOUD_ROWS).contains(rows)) {
        push_hazard(
            report,
            plugin_name,
            record,
            "fo4-loader-wthr-pnam-row-count".into(),
            "PNAM",
            "WTHR.PNAM[0]".into(),
            format!("{label} has {rows} PNAM cloud rows; FO4 exposes at most {MAX_CLOUD_ROWS} cloud layers"),
        );
    }
    if let (Some(pnam), Some(jnam)) = (pnam_rows, jnam_rows)
        && pnam != jnam
    {
        push_hazard(
            report,
            plugin_name,
            record,
            "fo4-loader-wthr-cloud-table-row-count".into(),
            "JNAM",
            "WTHR.JNAM[0]".into(),
            format!("{label} has {pnam} PNAM rows but {jnam} JNAM rows; FO4 cloud color/alpha tables must align"),
        );
    }

    let dalc_count = record.subrecords_of("DALC").count();
    if dalc_count != DALC_ROWS {
        push_hazard(
            report,
            plugin_name,
            record,
            "fo4-loader-wthr-dalc-row-count".into(),
            "DALC",
            "WTHR.DALC".into(),
            format!("{label} has {dalc_count} DALC rows; FO4 requires exactly {DALC_ROWS}"),
        );
    }
    for (occurrence, sub) in record.subrecords_of("DALC").enumerate() {
        if sub.data.len() != ROW_SIZE {
            push_hazard(
                report,
                plugin_name,
                record,
                "fo4-loader-wthr-dalc-row-size".into(),
                "DALC",
                format!("WTHR.DALC[{occurrence}]"),
                format!(
                    "{label} has {}-byte DALC row {occurrence}; FO4 requires exactly {ROW_SIZE} bytes",
                    sub.data.len()
                ),
            );
        }
    }

    let singletons: Vec<&str> = REQUIRED.iter().copied().filter(|sig| !matches!(*sig, "RNAM" | "QNAM")).collect();
    report_duplicate_subrecords(report, plugin_name, record, &singletons);
}
