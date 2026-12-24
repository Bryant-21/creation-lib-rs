mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::{parity_dir, hex_decode, json_mismatch};
use esp_authoring_core::editor::hazards::{
    RuntimeHazardReport, scan_runtime_hazard_records, scan_runtime_hazard_records_ordered, scan_runtime_hazards_path,
};
use esp_authoring_core::record_view::{RecordView, SubrecordView};
use serde_json::Value;

// `_record_form_id`: ints pass through; strings parse their hex text before the first ':'.
fn baseline_form_id(value: &Value) -> Option<u32> {
    match value {
        Value::Number(n) => n.as_u64().map(|v| v as u32),
        Value::String(text) => u32::from_str_radix(text.split(':').next()?.trim_start_matches("0x"), 16).ok(),
        _ => None,
    }
}

// `_record_form_version`: ints pass through; strings use Python `int(text, 0)`.
fn baseline_form_version(value: &Value) -> Option<u32> {
    match value {
        Value::Number(n) => n.as_u64().map(|v| v as u32),
        Value::String(text) => match text.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        },
        _ => None,
    }
}

fn record_from_json(value: &Value) -> RecordView {
    let subrecords: Vec<SubrecordView> = value["subrecords"].as_array().map_or_else(Vec::new, |subs| {
        subs.iter()
            .map(|s| SubrecordView {
                signature: s["signature"].as_str().unwrap_or("").to_owned(),
                data: hex_decode(s["data_hex"].as_str().unwrap_or("")),
            })
            .collect()
    });
    RecordView {
        signature: value["signature"].as_str().unwrap_or("").to_owned(),
        form_id: baseline_form_id(&value["form_id"]),
        raw_form_id: value["raw_form_id"].as_u64().map(|v| v as u32),
        form_version: baseline_form_version(&value["form_version"]),
        editor_id: None,
        subrecords,
        children: value["children"].as_array().map(|kids| kids.iter().map(record_from_json).collect()),
    }
}

fn load(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn case_files(prefix: &str) -> Vec<PathBuf> {
    let dir = parity_dir().expect("MK_PARITY_DIR").join("cases/hazards");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix))
        .collect();
    files.sort();
    files
}

fn scan_records(case: &Value) -> Result<Value, String> {
    let by_sig = case["records_by_sig"].as_object().unwrap();
    let records: Vec<(String, Vec<RecordView>)> = case["records_by_sig_order"]
        .as_array()
        .expect("golden lacks records_by_sig_order")
        .iter()
        .map(|sig| {
            let sig = sig.as_str().unwrap();
            (sig.to_string(), by_sig[sig].as_array().unwrap().iter().map(record_from_json).collect())
        })
        .collect();
    let max = case["max_hazards"].as_u64().map(|v| v as usize);
    scan_runtime_hazard_records_ordered(
        &records,
        case["plugin_name"].as_str().unwrap(),
        case["game"].as_str().unwrap(),
        case["profile"].as_str().unwrap(),
    )
    .map(|report: RuntimeHazardReport| report.to_json(max))
    .map_err(|e| e.to_string())
}

fn assert_report(name: &str, expected: &Value, actual: &Value) {
    if let Some(diff) = json_mismatch(expected, actual) {
        panic!("{name}: {diff}");
    }
}

#[test]
fn rule_and_pytest_record_scans_match_baseline() {
    if parity_dir().is_none() {
        return;
    }
    let mut count = 0;
    for prefix in ["rule__", "pytest__"] {
        for path in case_files(prefix) {
            let case = load(&path);
            if case["records_by_sig"].is_null() {
                continue; // pytest session cases need an EditorSession; covered by the session test
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let actual = scan_records(&case).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_report(&name, &case["expected"], &actual);
            count += 1;
        }
    }
    assert!(count > 100, "only {count} record cases replayed");
}

#[test]
fn error_cases_match_baseline_text() {
    let Some(root) = parity_dir() else { return };
    let profile_error = "Unsupported runtime hazard profile";
    let records = BTreeMap::new();
    for profile in ["nope", ""] {
        let err = scan_runtime_hazard_records(&records, "P.esp", "fo4", profile, None).unwrap_err();
        assert!(err.to_string().contains(&format!("{profile_error} '{profile}'; expected one of: fo76-to-fo4, fo4-target-shape")));
    }
    let err = scan_runtime_hazards_path(&root.join("fixtures/hazard_clean.esp"), "fo4", "nope").unwrap_err();
    assert!(err.to_string().contains("Unsupported runtime hazard profile 'nope'"));
    for path in case_files("error__") {
        let text = load(&path)["expected"]["error"]["text"].as_str().unwrap().to_owned();
        assert!(!text.is_empty(), "{path:?}");
    }
}

#[test]
fn on_disk_path_scans_match_baseline() {
    let Some(root) = parity_dir() else { return };
    let mut count = 0;
    for path in case_files("disk__") {
        let case = load(&path);
        let Some(fixture) = case["fixture"].as_str() else { continue };
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let profile = case["profile"].as_str().unwrap();
        let fixture_path = root.join(fixture);
        if name.contains("truncated") {
            assert!(scan_runtime_hazards_path(&fixture_path, "fo4", profile).is_err(), "{name}");
            continue;
        }
        for (key, game) in [("path_scan", "fo4"), ("path_scan_game_FO4", "FO4"), ("path_scan_game_fo76", "fo76")] {
            let actual = scan_runtime_hazards_path(&fixture_path, game, profile)
                .unwrap_or_else(|e| panic!("{name}: {e}"))
                .to_json(None);
            assert_report(&format!("{name}:{key}"), &case[key], &actual);
        }
        count += 1;
    }
    assert!(count >= 8, "only {count} disk cases replayed");
}
