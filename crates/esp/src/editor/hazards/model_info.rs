#![allow(dead_code)] // not yet called by the hazard driver
use super::types::{RuntimeHazard, RuntimeHazardReport};
use crate::record_view::RecordView;

pub(super) const MODEL_INFO_COUNTER4_VERSION: u32 = 131;
const HEADER_SIZE: usize = 20;
const ENTRY_SIZE: usize = 12;
const MODEL_INFO_SIGS: [&str; 6] = ["MODT", "MO2T", "MO3T", "MO4T", "MO5T", "DMDT"];
const DISTANT_LOD_MNAM_SIZE: usize = 1040;
const MNAM_RECORD_SIGS: [&str; 33] = [
    "ACHR", "CAMS", "CMPO", "COLL", "EXPL", "FACT", "FURN", "HAZD", "LCTN", "LTEX", "MATT", "MOVT",
    "NAVM", "OMOD", "PARW", "PBAR", "PBEA", "PCON", "PFLA", "PGRE", "PHZD", "PMIS", "RACE", "REFR",
    "SMQN", "SNCT", "SOPM", "SPGD", "STAT", "TERM", "TXST", "WRLD", "WTHR",
];

pub(super) fn loader_hazard(
    plugin_name: &str,
    record: &RecordView,
    record_sig: &str,
    subrecord_sig: Option<&str>,
    rule_id: &str,
    path: String,
    message: String,
) -> RuntimeHazard {
    RuntimeHazard {
        rule_id: rule_id.to_owned(),
        message,
        plugin_name: plugin_name.to_owned(),
        form_id: record.form_id(),
        record_sig: Some(record_sig.to_owned()),
        subrecord_sig: subrecord_sig.map(str::to_owned),
        path: Some(path),
        severity: "error".to_owned(),
        category: "runtime_hazard".to_owned(),
    }
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().expect("4 bytes"))
}

pub(super) fn model_info_error(data: &[u8]) -> Option<String> {
    if data.len() < HEADER_SIZE {
        return Some(format!(
            "payload is {} bytes; FO4 model-info header requires 20",
            data.len()
        ));
    }
    let counter_count = u32_at(data, 0);
    if counter_count != 4 {
        return Some(format!("counter_count is {counter_count}; FO4 requires 4"));
    }
    let num_textures = u32_at(data, 4) as usize;
    let num_addon_nodes = u32_at(data, 8) as usize;
    let num_materials = u32_at(data, 16) as usize;
    let mut remaining = data.len() - HEADER_SIZE;

    if num_textures > remaining / ENTRY_SIZE {
        return Some(format!("texture count {num_textures} exceeds the {}-byte payload", data.len()));
    }
    remaining -= num_textures * ENTRY_SIZE;
    if num_addon_nodes > remaining / 4 {
        return Some(format!(
            "addon-node count {num_addon_nodes} exceeds the {}-byte payload",
            data.len()
        ));
    }
    remaining -= num_addon_nodes * 4;
    if num_materials > remaining / ENTRY_SIZE {
        return Some(format!("material count {num_materials} exceeds the {}-byte payload", data.len()));
    }
    remaining -= num_materials * ENTRY_SIZE;
    if remaining != 0 {
        return Some(format!(
            "payload is {} bytes; counters require exactly {}",
            data.len(),
            data.len() - remaining
        ));
    }
    None
}

pub(super) fn scan_model_info_payloads(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
) {
    match record.form_version {
        Some(version) if version >= MODEL_INFO_COUNTER4_VERSION => {}
        _ => return,
    }
    let record_sig = record.signature.as_str();
    let mut occurrences: Vec<(&str, usize)> = Vec::new();
    for sub in &record.subrecords {
        let sig = sub.signature.as_str();
        if !MODEL_INFO_SIGS.contains(&sig) {
            continue;
        }
        let occurrence = match occurrences.iter_mut().find(|(s, _)| *s == sig) {
            Some((_, n)) => {
                *n += 1;
                *n - 1
            }
            None => {
                occurrences.push((sig, 1));
                0
            }
        };
        if let Some(error) = model_info_error(&sub.data) {
            report.hazards.push(loader_hazard(
                plugin_name,
                record,
                record_sig,
                Some(sig),
                "fo4-loader-invalid-model-info",
                format!("{record_sig}.{sig}[{occurrence}]"),
                format!("{} has invalid {sig} model info: {error}", record_label(record_sig, record)),
            ));
        }
    }
}

pub(super) fn scan_mnam_payloads(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
) {
    let record_sig = record.signature.as_str();
    if record_sig.is_empty() {
        return;
    }
    for (occurrence, sub) in record.subrecords_of("MNAM").enumerate() {
        let schema_disallows = !MNAM_RECORD_SIGS.contains(&record_sig);
        let illegal_distant_lod = sub.data.len() == DISTANT_LOD_MNAM_SIZE && record_sig != "STAT";
        if !schema_disallows && !illegal_distant_lod {
            continue;
        }
        let (rule_id, reason) = if schema_disallows {
            ("fo4-loader-mnam-disallowed-record", "FO4's record schema does not allow MNAM")
        } else {
            (
                "fo4-loader-mnam-illegal-distant-lod",
                "FO4's 1040-byte distant-LOD MNAM belongs only on STAT",
            )
        };
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            record_sig,
            Some("MNAM"),
            rule_id,
            format!("{record_sig}.MNAM[{occurrence}]"),
            format!("{} has {}-byte MNAM; {reason}", record.label(), sub.data.len()),
        ));
    }
}

pub(super) fn record_label(record_sig: &str, record: &RecordView) -> String {
    let form = match record.form_id() {
        Some(id) => format!("0x{id:08X}"),
        None => "unknown form".to_owned(),
    };
    match record.editor_id() {
        Some(editor_id) => format!("{record_sig} {form} {editor_id}"),
        None => format!("{record_sig} {form}"),
    }
}
