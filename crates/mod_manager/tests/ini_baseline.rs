//! `ini.rs` against outputs captured from CPython's `configparser` (`tests/data/ini_baseline.json`).

use mod_manager::ini::{Ini, IniOptions};
use serde_json::Value;

fn pairs(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_string(),
                pair[1].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn matches_configparser_for_every_captured_case() {
    let captured: Value =
        serde_json::from_str(include_str!("data/ini_baseline.json")).expect("captured json");
    let cases = captured["cases"].as_array().unwrap();
    assert!(cases.len() >= 30);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let strict = case["strict"].as_bool().unwrap();
        let options = if case["entry"] == "file" {
            IniOptions::read_file(strict)
        } else {
            IniOptions::read_string(strict, case["preserve_case"].as_bool().unwrap())
        };
        let parsed = Ini::parse(case["text"].as_str().unwrap(), options);
        if let Some(message) = case.get("error") {
            let error = parsed.expect_err(name);
            assert_eq!(error.to_string(), message.as_str().unwrap(), "{name}");
            continue;
        }
        let ini = parsed.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(ini.defaults(), pairs(&case["defaults"]).as_slice(), "{name}");
        let expected: Vec<&str> = case["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|section| section[0].as_str().unwrap())
            .collect();
        assert_eq!(ini.sections().collect::<Vec<_>>(), expected, "{name}");
        for section in case["sections"].as_array().unwrap() {
            let section_name = section[0].as_str().unwrap();
            assert_eq!(
                ini.items(section_name).unwrap(),
                pairs(&case["items"][section_name]),
                "{name}/{section_name}"
            );
        }
    }
}
