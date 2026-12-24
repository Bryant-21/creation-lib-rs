#![allow(dead_code)] // not yet called by the hazard driver
use super::model_info::{
    loader_hazard, model_info_error, record_label, MODEL_INFO_COUNTER4_VERSION,
};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

pub(super) fn scan_proj_target_shape(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
) {
    let label = record_label("PROJ", record);
    let mut add = |sub: &str, rule: &str, path: String, message: String| {
        report.hazards.push(loader_hazard(plugin_name, record, "PROJ", Some(sub), rule, path, message));
    };
    let mut occurrences = [0usize; 3];
    let mut found_dnam = false;

    for sub in &record.subrecords {
        let slot = match sub.signature.as_str() {
            "DATA" => 0,
            "DNAM" => 1,
            "NAM2" => 2,
            _ => continue,
        };
        let sig = sub.signature.as_str();
        let occurrence = occurrences[slot];
        occurrences[slot] += 1;
        let data = &sub.data;
        let path = format!("PROJ.{sig}[{occurrence}]");

        if sig == "DNAM" {
            found_dnam = true;
            if data.len() != 93 {
                add(
                    sig,
                    "fo4-loader-proj-dnam-size",
                    path,
                    format!(
                        "{label} has {}-byte DNAM; FO4 requires the exact 93-byte projectile data layout",
                        data.len()
                    ),
                );
            }
        } else if sig == "DATA" && !data.is_empty() {
            add(
                sig,
                "fo4-loader-proj-nonempty-data",
                path,
                format!(
                    "{label} has nonempty {}-byte DATA; FO4's projectile DATA subrecord is an empty marker",
                    data.len()
                ),
            );
        } else if sig == "NAM2" {
            // Version >= 131 NAM2 must already use the four-counter layout; older NAM2 is skipped.
            if let Some(version) = record.form_version.filter(|v| *v >= MODEL_INFO_COUNTER4_VERSION)
                && let Some(error) = model_info_error(data)
            {
                add(
                    sig,
                    "fo4-loader-proj-legacy-nam2-model-info",
                    path,
                    format!("{label} has source-layout NAM2 model info incompatible with FO4 v{version}: {error}"),
                );
            }
        }
    }

    if !found_dnam {
        add(
            "DNAM",
            "fo4-loader-proj-missing-dnam",
            "PROJ.DNAM".to_owned(),
            format!("{label} is missing required DNAM; FO4 requires one 93-byte projectile data payload"),
        );
    }
}
