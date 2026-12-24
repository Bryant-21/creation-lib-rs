use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

pub(super) fn scan_refr_xloc(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    for (occurrence, sub) in record.subrecords_of("XLOC").enumerate() {
        if sub.data.len() == 16 {
            continue;
        }
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            "REFR",
            Some("XLOC"),
            "fo4-loader-refr-xloc-size",
            format!("REFR.XLOC[{occurrence}]"),
            format!(
                "{} has {}-byte XLOC; FO4 requires the exact 16-byte lock-data layout",
                record_label("REFR", record),
                sub.data.len()
            ),
        ));
    }
}

pub(super) fn scan_exact_subrecord_size(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
    record_sig: &str,
    subrecord_sig: &str,
    expected_size: usize,
    required: bool,
) {
    let rule_base = format!("fo4-loader-{}", record_sig.to_lowercase());
    let sub_lower = subrecord_sig.to_lowercase();
    let label = record_label(record_sig, record);
    if record.subrecords_of(subrecord_sig).next().is_none() {
        if required {
            report.hazards.push(loader_hazard(
                plugin_name,
                record,
                record_sig,
                Some(subrecord_sig),
                &format!("{rule_base}-missing-{sub_lower}"),
                format!("{record_sig}.{subrecord_sig}"),
                format!("{label} is missing {subrecord_sig}; FO4 requires exactly {expected_size} bytes"),
            ));
        }
        return;
    }
    for (occurrence, sub) in record.subrecords_of(subrecord_sig).enumerate() {
        if sub.data.len() == expected_size {
            continue;
        }
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            record_sig,
            Some(subrecord_sig),
            &format!("{rule_base}-{sub_lower}-size"),
            format!("{record_sig}.{subrecord_sig}[{occurrence}]"),
            format!(
                "{label} has {}-byte {subrecord_sig}; FO4 requires exactly {expected_size} bytes",
                sub.data.len()
            ),
        ));
    }
}
