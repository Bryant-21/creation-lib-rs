use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::plugin_runtime::authoring::authoring_serialize::compact_vmad_payload_json;
use crate::record_view::RecordView;

/// FO4's `ObjectBindPolicy::Read*FragmentExtraInfo` skips the block's inline script entry below version 3,
/// and `ReadExtraInfo` drops the whole block below version 2.
pub(super) fn scan_fragment_block_version(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let sig = record.signature.as_str();
    for sub in record.subrecords_of("VMAD") {
        let Some(payload) = compact_vmad_payload_json(&sub.data, &[], plugin_name, Some(sig)) else { continue };
        let block = &payload["Script Fragments"];
        let Some(version) = block["Version"].as_i64() else { continue };
        let names_a_script = block["Script"]["ScriptName"].as_str().is_some_and(|name| !name.is_empty());
        if version >= 3 || (version == 2 && !names_a_script) {
            continue;
        }
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            sig,
            Some("VMAD"),
            "fo4-vmad-fragment-block-version",
            format!("{sig}.VMAD.Script Fragments.Version"),
            format!(
                "{} has a VMAD fragment block of version {version}; FO4 needs version 3 for its inline script entry and misreads or drops the block otherwise",
                record_label(sig, record)
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_view::SubrecordView;

    fn info_vmad(fragment_version: u8, script: &str) -> Vec<u8> {
        let mut d = 6u16.to_le_bytes().to_vec();
        d.extend(2u16.to_le_bytes());
        d.extend(0u16.to_le_bytes());
        d.push(fragment_version);
        d.push(0);
        d.extend((script.len() as u16).to_le_bytes());
        d.extend(script.as_bytes());
        d.extend([0, 0, 0]);
        d
    }

    fn hazards(vmad: Vec<u8>) -> usize {
        let record = RecordView {
            signature: "INFO".to_owned(),
            form_id: Some(0x800),
            raw_form_id: Some(0x800),
            form_version: Some(131),
            editor_id: None,
            subrecords: vec![SubrecordView::new("VMAD", &vmad)],
            children: None,
        };
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo76-to-fo4");
        scan_fragment_block_version(&mut report, "P.esp", &record);
        report.hazards.len()
    }

    #[test]
    fn a_fragment_block_the_engine_misreads_is_a_hazard() {
        assert_eq!(hazards(info_vmad(2, "TIF_X")), 1);
        assert_eq!(hazards(info_vmad(1, "")), 1);
        assert_eq!(hazards(info_vmad(3, "TIF_X")), 0);
        assert_eq!(hazards(info_vmad(2, "")), 0);
    }
}
