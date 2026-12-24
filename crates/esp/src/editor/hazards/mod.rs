pub mod efsh;
pub mod generic;
pub mod imad;
pub mod kssm;
pub mod ligh;
pub mod model_info;
pub mod navi;
pub mod navm;
pub mod npc_qust_term;
pub mod proj;
pub mod types;
pub mod vmad;
pub mod wthr;

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::EspResult;
use crate::record_view::{RecordView, inspection_records};
pub use types::{FO4_TARGET_SHAPE_PROFILE, FO76_TO_FO4_PROFILE, RuntimeHazard, RuntimeHazardReport};
use types::validate_profile;

const FO76_TO_FO4_RECORD_SIGS: [&str; 11] =
    ["IMAD", "INFO", "LGTM", "MISC", "NPC_", "PACK", "PERK", "PROJ", "QUST", "SCEN", "TERM"];
const TARGET_SHAPE_RECORD_SIGS: [&str; 9] = ["HDPT", "IMAD", "KSSM", "LGTM", "LIGH", "MISC", "NPC_", "PACK", "SNDR"];
const LAYOUT_RECORD_SIGS: [&str; 5] = ["EFSH", "NAVI", "NAVM", "REFR", "WTHR"];
const MODEL_INFO_AND_MNAM_SIGS: [&str; 7] = ["DMDT", "MNAM", "MO2T", "MO3T", "MO4T", "MO5T", "MODT"];
const LGTM_DALC_SIZE: usize = 32;
const MISC_DATA_SIZE: usize = 8;

type OrderedRecords<'a> = [(&'a str, &'a [RecordView])];

/// Scan supplied records (sorted-signature order). A supplied `report` is extended and returned.
pub fn scan_runtime_hazard_records(
    records_by_sig: &BTreeMap<String, Vec<RecordView>>,
    plugin_name: &str,
    game: &str,
    profile: &str,
    report: Option<RuntimeHazardReport>,
) -> EspResult<RuntimeHazardReport> {
    let ordered: Vec<(&str, &[RecordView])> =
        records_by_sig.iter().map(|(sig, records)| (sig.as_str(), records.as_slice())).collect();
    scan_ordered(&ordered, plugin_name, game, profile, report)
}

/// Like [`scan_runtime_hazard_records`] but keeps the caller's signature order (Python dict insertion order).
pub fn scan_runtime_hazard_records_ordered(
    records_by_sig: &[(String, Vec<RecordView>)],
    plugin_name: &str,
    game: &str,
    profile: &str,
) -> EspResult<RuntimeHazardReport> {
    let ordered: Vec<(&str, &[RecordView])> =
        records_by_sig.iter().map(|(sig, records)| (sig.as_str(), records.as_slice())).collect();
    scan_ordered(&ordered, plugin_name, game, profile, None)
}

/// Scan one already-loaded plugin handle. `game` is case-folded.
pub fn scan_runtime_hazards_handle(
    handle: u64,
    plugin_name: &str,
    game: &str,
    profile: &str,
) -> EspResult<RuntimeHazardReport> {
    validate_profile(profile)?;
    let game = game.to_lowercase();
    if game != "fo4" {
        return Ok(RuntimeHazardReport::new(plugin_name, &game, profile));
    }
    let target_shape = profile == FO4_TARGET_SHAPE_PROFILE;
    let (signatures, subrecord_signatures): (Vec<&str>, Vec<&str>) = if target_shape {
        (TARGET_SHAPE_RECORD_SIGS.to_vec(), Vec::new())
    } else {
        let mut sigs: Vec<&str> = FO76_TO_FO4_RECORD_SIGS.iter().chain(&LAYOUT_RECORD_SIGS).copied().collect();
        sigs.sort_unstable();
        (sigs, MODEL_INFO_AND_MNAM_SIGS.to_vec())
    };
    // Python dict insertion order: first appearance of each signature decides the final cross-signature loop.
    let mut groups: Vec<(String, Vec<RecordView>)> = Vec::new();
    for record in inspection_records(handle, &signatures, &subrecord_signatures)? {
        let selected = if target_shape {
            TARGET_SHAPE_RECORD_SIGS.contains(&record.signature.as_str())
        } else {
            FO76_TO_FO4_RECORD_SIGS.contains(&record.signature.as_str())
                || LAYOUT_RECORD_SIGS.contains(&record.signature.as_str())
                || record.has_any(&MODEL_INFO_AND_MNAM_SIGS)
        };
        if !selected {
            continue;
        }
        match groups.iter_mut().find(|(sig, _)| *sig == record.signature) {
            Some((_, records)) => records.push(record),
            None => groups.push((record.signature.clone(), vec![record])),
        }
    }
    let ordered: Vec<(&str, &[RecordView])> =
        groups.iter().map(|(sig, records)| (sig.as_str(), records.as_slice())).collect();
    scan_ordered(&ordered, plugin_name, &game, profile, None)
}

pub fn scan_runtime_hazards_path(plugin_path: &Path, game: &str, profile: &str) -> EspResult<RuntimeHazardReport> {
    validate_profile(profile)?;
    let name = plugin_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if game.to_lowercase() != "fo4" {
        return Ok(RuntimeHazardReport::new(&name, game, profile));
    }
    let path = plugin_path.to_string_lossy();
    let handle = crate::plugin_runtime::plugin_handle_load_index_native(&path, Some(game), None, None)?;
    let report = scan_runtime_hazards_handle(handle, &name, game, profile);
    crate::plugin_runtime::plugin_handle_close_native(handle);
    report
}

fn scan_ordered(
    records_by_sig: &OrderedRecords,
    plugin_name: &str,
    game: &str,
    profile: &str,
    report: Option<RuntimeHazardReport>,
) -> EspResult<RuntimeHazardReport> {
    validate_profile(profile)?;
    let mut report = report.unwrap_or_else(|| RuntimeHazardReport::new(plugin_name, game, profile));
    if game.to_lowercase() != "fo4" {
        return Ok(report);
    }
    let leaves = |sig: &str| -> Vec<&RecordView> {
        records_by_sig
            .iter()
            .filter(|(key, _)| *key == sig)
            .flat_map(|(_, records)| records.iter().flat_map(RecordView::flatten))
            .collect()
    };
    for record in leaves("IMAD") {
        imad::scan_imad_runtime_arrays(&mut report, plugin_name, record);
    }
    for record in leaves("LGTM") {
        generic::scan_exact_subrecord_size(&mut report, plugin_name, record, "LGTM", "DALC", LGTM_DALC_SIZE, true);
    }
    for record in leaves("MISC") {
        generic::scan_exact_subrecord_size(&mut report, plugin_name, record, "MISC", "DATA", MISC_DATA_SIZE, false);
    }
    let npc_records = leaves("NPC_");
    if profile == FO4_TARGET_SHAPE_PROFILE {
        let npc_package_ids = npc_qust_term::npc_package_ids(npc_records.iter().copied());
        for record in leaves("PACK") {
            npc_qust_term::scan_combat_only_package_runs_as_normal(&mut report, plugin_name, record, &npc_package_ids);
        }
        for record in leaves("LIGH") {
            ligh::scan_shadow_spotlight_near_clip(&mut report, plugin_name, record);
        }
        let worn = npc_qust_term::npc_head_part_ids(npc_records.iter().copied());
        npc_qust_term::scan_face_parts_without_tri(&mut report, plugin_name, &leaves("HDPT"), &worn);
        kssm::scan_kssm_fire_descriptors(&mut report, plugin_name, &leaves("KSSM"), &leaves("SNDR"));
        return Ok(report);
    }
    for record in npc_records {
        npc_qust_term::scan_npc_template_self_slots(&mut report, plugin_name, record);
    }
    for record in leaves("PROJ") {
        proj::scan_proj_target_shape(&mut report, plugin_name, record);
    }
    for record in leaves("QUST") {
        npc_qust_term::scan_qust_event_alias_fill(&mut report, plugin_name, record);
    }
    for record in leaves("TERM") {
        npc_qust_term::scan_term_marker_parameters(&mut report, plugin_name, record);
    }
    for sig in ["INFO", "PACK", "PERK", "QUST", "SCEN"] {
        for record in leaves(sig) {
            vmad::scan_fragment_block_version(&mut report, plugin_name, record);
        }
    }
    for record in leaves("REFR") {
        generic::scan_refr_xloc(&mut report, plugin_name, record);
    }
    for record in leaves("EFSH") {
        efsh::scan_efsh_target_shape(&mut report, plugin_name, record);
    }
    for record in leaves("WTHR") {
        wthr::scan_wthr_target_shape(&mut report, plugin_name, record);
    }
    for record in leaves("NAVI") {
        navi::scan_navi_target_shape(&mut report, plugin_name, record);
    }
    navm::scan_navm_records(&mut report, plugin_name, &leaves("NAVM"));
    for (_, records) in records_by_sig {
        for record in records.iter().flat_map(RecordView::flatten) {
            model_info::scan_model_info_payloads(&mut report, plugin_name, record);
            model_info::scan_mnam_payloads(&mut report, plugin_name, record);
        }
    }
    Ok(report)
}
