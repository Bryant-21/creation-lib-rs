//! Per-file validation report in the `modkit nif validate` JSON shape, shared by the CLI and the
//! toolkit NIF Validator.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::processor_catalog::check_id_for_finding_rule;
use crate::validation::validate_nif_file_with_options;

fn finding_row(severity: &str, rule: &str, check: &str, block_id: Option<usize>, block_type: &Option<String>, field: &Option<String>, message: &str) -> Value {
    json!({"severity": severity, "rule": rule, "check": check, "block_id": block_id,
        "block_type": block_type, "field": field, "message": message})
}

/// NIF/KF through the native validator (fixing into `target` when `fix`); DDS audit-only, copied to a
/// different `target`.
pub fn file_report(file: &Path, target: Option<&Path>, fix: bool, include_optional: bool) -> Result<Map<String, Value>, String> {
    let mut map = Map::new();
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("dds")) {
        let report = directxtex_native::validate_dds_file(file, include_optional)?;
        if let Some(target) = target.filter(|t| *t != file) {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            source_vfs::copy(file, target).map_err(|e| e.to_string())?;
        }
        let findings: Vec<Value> = report
            .findings
            .iter()
            .map(|f| finding_row(f.severity, f.rule, f.check(), None, &None, &None, &f.message))
            .collect();
        for (k, v) in [
            ("game", json!("dds")),
            ("changed", json!(false)),
            ("changes", json!([])),
            ("warnings", json!([])),
            ("width", json!(report.width)),
            ("height", json!(report.height)),
            ("findings", json!(findings)),
        ] {
            map.insert(k.into(), v);
        }
    } else {
        let report = validate_nif_file_with_options(file, target, fix, include_optional).map_err(|e| e.to_string())?;
        let findings: Vec<Value> = report
            .findings
            .iter()
            .map(|f| {
                finding_row(&f.severity, &f.rule, check_id_for_finding_rule(&f.rule), f.block_id, &f.block_type, &f.field, &f.message)
            })
            .collect();
        for (k, v) in [
            ("game", json!(report.game)),
            ("changed", json!(report.changed)),
            ("changes", json!(report.changes)),
            ("warnings", json!(report.warnings)),
            ("findings", json!(findings)),
        ] {
            map.insert(k.into(), v);
        }
    }
    Ok(map)
}
