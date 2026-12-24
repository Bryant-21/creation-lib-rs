// shortcut: no caller until the hazard driver lands
#![allow(dead_code)]

use super::types::{RuntimeHazard, RuntimeHazardReport};
use crate::record_view::RecordView;

const CURRENT_FORM_VERSION: u32 = 106;
const DNAM_SIZE: usize = 157;
const LEGACY_DNAM_SIZE: usize = 395;

pub(super) fn push_hazard(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
    rule_id: String,
    subrecord_sig: &str,
    path: String,
    message: String,
) {
    report.hazards.push(RuntimeHazard {
        rule_id,
        message,
        plugin_name: plugin_name.to_owned(),
        form_id: record.form_id(),
        record_sig: Some(record.signature.clone()),
        subrecord_sig: Some(subrecord_sig.to_owned()),
        path: Some(path),
        severity: "error".to_owned(),
        category: "runtime_hazard".to_owned(),
    });
}

pub(super) fn report_duplicate_subrecords(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
    signatures: &[&str],
) {
    let record_sig = record.signature.as_str();
    for sub_sig in signatures {
        let count = record.subrecords_of(sub_sig).count();
        if count <= 1 {
            continue;
        }
        push_hazard(
            report,
            plugin_name,
            record,
            format!("fo4-loader-{}-duplicate-{}", record_sig.to_lowercase(), sub_sig.to_lowercase()),
            sub_sig,
            format!("{record_sig}.{sub_sig}"),
            format!(
                "{} has {count} {sub_sig} subrecords; FO4's target layout allows exactly one",
                record.label()
            ),
        );
    }
}

fn is_valid_zstring(data: &[u8]) -> bool {
    data.split_last().is_some_and(|(last, rest)| *last == 0 && !rest.contains(&0))
}

pub(super) fn scan_efsh_target_shape(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    const REQUIRED: [&str; 5] = ["ICON", "NAM7", "NAM8", "DATA", "DNAM"];
    let label = record.label();
    for sig in REQUIRED {
        if record.subrecords_of(sig).next().is_none() {
            push_hazard(
                report,
                plugin_name,
                record,
                "fo4-loader-efsh-missing-target-subrecord".into(),
                sig,
                format!("EFSH.{sig}"),
                format!("{label} is missing required {sig}; FO4 requires the rebuilt target EFSH contract"),
            );
        }
    }
    for (occurrence, sub) in record.subrecords_of("ICON").enumerate() {
        if !is_valid_zstring(&sub.data) {
            push_hazard(
                report,
                plugin_name,
                record,
                "fo4-loader-efsh-invalid-icon".into(),
                "ICON",
                format!("EFSH.ICON[{occurrence}]"),
                format!("{label} has invalid ICON data; FO4 requires one null-terminated fill-texture path"),
            );
        }
    }
    for (occurrence, sub) in record.subrecords_of("DATA").enumerate() {
        if !sub.data.is_empty() {
            push_hazard(
                report,
                plugin_name,
                record,
                "fo4-loader-efsh-nonempty-data".into(),
                "DATA",
                format!("EFSH.DATA[{occurrence}]"),
                format!(
                    "{label} has nonempty {}-byte DATA; FO4's emitted EFSH DATA is an empty marker",
                    sub.data.len()
                ),
            );
        }
    }
    let form_version = record.form_version;
    for (occurrence, sub) in record.subrecords_of("DNAM").enumerate() {
        let len = sub.data.len();
        let legacy_ok = form_version.is_some_and(|v| v < CURRENT_FORM_VERSION) && len == LEGACY_DNAM_SIZE;
        if len == DNAM_SIZE || legacy_ok {
            continue;
        }
        let variant = match form_version {
            Some(v) if v >= CURRENT_FORM_VERSION => format!("v{v} requires {DNAM_SIZE}"),
            _ => format!("only a proven pre-v{CURRENT_FORM_VERSION} record may use {LEGACY_DNAM_SIZE}"),
        };
        push_hazard(
            report,
            plugin_name,
            record,
            "fo4-loader-efsh-dnam-size".into(),
            "DNAM",
            format!("EFSH.DNAM[{occurrence}]"),
            format!("{label} has {len}-byte DNAM; {variant} ({DNAM_SIZE} bytes for the emitted target layout)"),
        );
    }
    report_duplicate_subrecords(report, plugin_name, record, &REQUIRED);
}
