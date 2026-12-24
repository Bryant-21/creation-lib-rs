mod common;

use std::collections::BTreeSet;
use std::fs;

use common::{parity_dir, json_mismatch};
use esp_authoring_core::schema_meta::{SUPPORTED_GAMES, get_schema, schema_baseline_json};
use serde_json::Value;

const GAMES: [&str; 7] = ["fo4", "fo76", "skyrimse", "starfield", "fo3", "fnv", "oblivion"];

fn read(path: &std::path::Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

/// `notes` and `target_map` are Python-only and out of parity.
fn strip_python_only(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("notes");
            map.remove("target_map");
            map.values_mut().for_each(strip_python_only);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_python_only),
        _ => {}
    }
}

#[test]
fn schema_matches_golden_for_all_games() {
    let Some(dir) = parity_dir() else { return };
    let schema_dir = dir.join("schema");
    assert_eq!(GAMES.len(), SUPPORTED_GAMES.len());
    for game in GAMES {
        let index = read(&schema_dir.join(format!("{game}.index.json")));
        let dump = schema_baseline_json(game).unwrap();
        if let Some(out) = std::env::var_os("MK_PARITY_DUMP_DIR") {
            fs::write(std::path::Path::new(&out).join(format!("{game}.json")), dump.to_string()).unwrap();
        }
        let schema = get_schema(game).unwrap();

        assert_eq!(index["game"], dump["game"], "{game}");
        assert_eq!(index["localized_support"], dump["localized_support"], "{game}");
        let version: f64 = index["header_version"].as_str().unwrap().parse().unwrap();
        assert_eq!(version, schema.header_version, "{game} header_version");

        let order: Vec<&str> = schema.records.iter().map(|r| r.sig.as_str()).collect();
        let golden_order: Vec<&str> = index["record_order"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(order, golden_order, "{game} record order");
        assert_eq!(index["record_count"].as_u64().unwrap() as usize, order.len());

        let golden_enums: BTreeSet<&str> = index["enums"].as_object().unwrap().keys().map(String::as_str).collect();
        let rust_enums: BTreeSet<&str> = schema.enums.keys().map(String::as_str).collect();
        let missing: Vec<&str> = golden_enums.difference(&rust_enums).copied().collect();
        assert!(missing.is_empty(), "{game} enums missing from Rust: {missing:?}");
        assert!(rust_enums.is_subset(&golden_enums), "{game} extra Rust enums");

        let absent: BTreeSet<&str> = index["samples_absent"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for sig in index["samples_present"].as_array().unwrap() {
            let sig = sig.as_str().unwrap();
            assert!(!absent.contains(sig));
            let mut expected = read(&schema_dir.join(game).join("records").join(format!("{sig}.json")));
            strip_python_only(&mut expected);
            assert_eq!(json_mismatch(&expected, &dump["records"][sig]), None, "{game} {sig}");
        }
        for sig in absent {
            assert!(schema.record(sig).is_none(), "{game} {sig} should be absent");
        }
    }
}

#[test]
fn fo4_enums_match_golden() {
    let Some(dir) = parity_dir() else { return };
    let golden = read(&dir.join("schema/fo4/enums.json"));
    let dump = schema_baseline_json("fo4").unwrap();
    for (id, expected) in golden.as_object().unwrap() {
        let mut expected = expected.clone();
        strip_python_only(&mut expected);
        assert_eq!(json_mismatch(&expected, &dump["enums"][id]), None, "{id}");
    }
}

#[test]
fn consumers_match_golden() {
    let Some(dir) = parity_dir() else { return };
    let consumers = read(&dir.join("schema/consumers.json"));
    let supported: Vec<&str> = consumers["supported_games"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(supported, SUPPORTED_GAMES);

    let error = get_schema("nope").unwrap_err();
    assert_eq!(error.message(), consumers["unknown_game_error"]["text"].as_str().unwrap());

    let tnam = &get_schema("fo76").unwrap().enums["REFR.TNAM.type"];
    let labels: Vec<Value> = tnam.labels.iter().map(|(v, t)| serde_json::json!([v, t])).collect();
    assert_eq!(Value::Array(labels), consumers["fo76_REFR.TNAM.type_labels"]);

    for (game, per_sig) in consumers["partial_form_bits"].as_object().unwrap() {
        let schema = get_schema(game).unwrap();
        let mut actual = serde_json::Map::new();
        for record in &schema.records {
            let bits: Vec<Value> = record
                .record_flags
                .iter()
                .flat_map(|f| &f.bits)
                .filter(|b| b.name.to_lowercase() == "partial form")
                .map(|b| b.bit.into())
                .collect();
            if !bits.is_empty() {
                actual.insert(record.sig.clone(), Value::Array(bits));
            }
        }
        assert_eq!(json_mismatch(per_sig, &Value::Object(actual)), None, "partial_form_bits {game}");
    }

    let fo4 = get_schema("fo4").unwrap();
    for (key, probe) in consumers["enum_helpers_fo4"].as_object().unwrap() {
        let def = &fo4.enums[key];
        for (value, token) in probe["token"].as_object().unwrap() {
            assert_eq!(def.token_for_value(value.parse().unwrap()), token.as_str(), "{key} token {value}");
        }
        for (value, label) in probe["label"].as_object().unwrap() {
            assert_eq!(def.label_for_value(value.parse().unwrap()), label.as_str(), "{key} label {value}");
        }
        for (alias, resolved) in probe["resolve"].as_object().unwrap() {
            assert_eq!(def.resolve_token(alias), resolved.as_str().unwrap(), "{key} resolve {alias:?}");
        }
    }
}
