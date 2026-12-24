mod common;

use std::collections::HashMap;
use std::path::PathBuf;

use esp_authoring_core::topology_audit::audit_plugin_topology_native;
use esp_authoring_core::topology_report::{
    audit_topology_pair, compare_topology_reports, render_topology_report,
};
use serde_json::Value;

fn normalize_fixture_paths(value: Value, fixtures: &str) -> Value {
    match value {
        Value::String(text) => match text.strip_prefix(fixtures) {
            Some(rest) => Value::String(format!("<FIXTURE>{}", rest.replace('\\', "/"))),
            None => Value::String(text),
        },
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| normalize_fixture_paths(item, fixtures))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, normalize_fixture_paths(item, fixtures)))
                .collect(),
        ),
        other => other,
    }
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|err| panic!("invalid JSON text: {err}"))
}

fn check_value(expected: &Value, actual: &Value) -> Result<(), String> {
    common::json_mismatch(expected, actual).map_or(Ok(()), Err)
}

struct Replay {
    fixtures: PathBuf,
    fixtures_str: String,
    fo4_reports: HashMap<String, Value>,
    golden_pairs: HashMap<String, Value>,
    synthetic: HashMap<String, (Value, Value, Value)>,
}

impl Replay {
    fn fixture(&self, name: &str) -> PathBuf {
        self.fixtures.join(name)
    }

    fn fixture_name(&self, name: &str) -> String {
        self.fixture(name).to_string_lossy().into_owned()
    }

    fn audit_native(&self, name: &str, game: Option<&str>) -> Result<Value, String> {
        let text = audit_plugin_topology_native(&self.fixture_name(name), game)
            .map_err(|err| err.message().to_string())?;
        Ok(normalize_fixture_paths(parse_json(&text), &self.fixtures_str))
    }

    fn fo4_report(&mut self, name: &str) -> Value {
        if !self.fo4_reports.contains_key(name) {
            let report = self
                .audit_native(name, Some("fo4"))
                .unwrap_or_else(|err| panic!("fo4 audit of {name} failed: {err}"));
            self.fo4_reports.insert(name.to_string(), report);
        }
        self.fo4_reports[name].clone()
    }

    fn replay(&mut self, step: &Value) -> Result<(), String> {
        let op = step["op"].as_str().unwrap_or_default();
        let args = &step["args"];
        let expected = step.get("return_value");
        let expected_error = step.get("error");
        match op {
            "audit_plugin_topology" => {
                let game = args["game"].as_str();
                match self.audit_native(args["plugin"].as_str().unwrap_or_default(), game) {
                    Ok(actual) => check_value(expected.ok_or("expected an error")?, &actual),
                    Err(_) if expected_error.is_some() => Ok(()),
                    Err(err) => Err(format!("unexpected audit error: {err}")),
                }
            }
            "audit_plugin_topology_missing_file" => self
                .audit_native(args["plugin"].as_str().unwrap_or_default(), Some("fo4"))
                .err()
                .map(|_| ())
                .ok_or_else(|| "missing file audit unexpectedly succeeded".to_string()),
            "compare_topology_reports" => {
                let source = self.fo4_report(args["source"].as_str().unwrap_or_default());
                let output = self.fo4_report(args["output"].as_str().unwrap_or_default());
                check_value(
                    expected.ok_or("expected a return value")?,
                    &compare_topology_reports(&source, &output),
                )
            }
            "audit_topology_pair" => {
                let source = args["source"].as_str().unwrap_or_default();
                let output = args["output"].as_str().unwrap_or_default();
                let actual = audit_topology_pair(
                    &self.fixture(source),
                    &self.fixture(output),
                    Some("fo4"),
                    Some("fo4"),
                )
                .map_err(|err| err.message().to_string())?;
                let actual = normalize_fixture_paths(actual, &self.fixtures_str);
                check_value(expected.ok_or("expected a return value")?, &actual)
            }
            "render_topology_report" => {
                let pair = format!(
                    "{}|{}",
                    args["pair"]["source"].as_str().unwrap_or_default(),
                    args["pair"]["output"].as_str().unwrap_or_default()
                );
                let report = self.golden_pairs.get(&pair).ok_or("pair report missing")?;
                check_render(report, args["fmt"].as_str().unwrap_or_default(), step)
            }
            "compare_topology_reports_synthetic" => {
                let case = args["case"].as_str().unwrap_or_default();
                let (source, output, _) = self.synthetic.get(case).ok_or("synthetic case missing")?;
                check_value(
                    expected.ok_or("expected a return value")?,
                    &compare_topology_reports(source, output),
                )
            }
            "render_topology_report_synthetic" => {
                let case = args["case"].as_str().unwrap_or_default();
                let (source, output, equality) =
                    self.synthetic.get(case).ok_or("synthetic case missing")?;
                let report = serde_json::json!({
                    "schema_version": 1,
                    "source": source,
                    "output": output,
                    "equality": equality,
                });
                check_render(&report, args["fmt"].as_str().unwrap_or_default(), step)
            }
            other => Err(format!("unknown op {other}")),
        }
    }
}

fn check_render(report: &Value, fmt: &str, step: &Value) -> Result<(), String> {
    match (render_topology_report(report, fmt), step.get("error")) {
        (Err(err), Some(expected)) => {
            if err.message() == expected["message"].as_str().unwrap_or_default() {
                Ok(())
            } else {
                Err(format!("error message {:?} != {}", err.message(), expected["message"]))
            }
        }
        (Ok(actual), None) => {
            let expected = step["return_value"].as_str().ok_or("golden render is not a string")?;
            if matches!(fmt.to_lowercase().as_str(), "json" | "compact") {
                check_value(&parse_json(expected), &parse_json(&actual))
            } else if actual == expected {
                Ok(())
            } else {
                Err(format!("rendered text differs:\n--- expected\n{expected}\n--- actual\n{actual}"))
            }
        }
        (Ok(actual), Some(_)) => Err(format!("expected an error, rendered {actual:.80}")),
        (Err(err), None) => Err(format!("unexpected render error: {err}")),
    }
}

#[test]
fn parity_topology_steps_match_baseline() {
    let Some(dir) = common::parity_dir() else {
        eprintln!("skipping parity_topology: MK_PARITY_DIR unset");
        return;
    };
    let golden_path = dir.join("g4").join("topology").join("topology.json");
    let golden = parse_json(&std::fs::read_to_string(&golden_path).expect("read topology golden"));
    let steps = golden["steps"].as_array().expect("steps array");

    let fixtures = dir.join("g4").join("fixtures");
    let fixtures_str = fixtures.to_string_lossy().into_owned();
    let mut replay = Replay {
        fixtures,
        fixtures_str,
        fo4_reports: HashMap::new(),
        golden_pairs: HashMap::new(),
        synthetic: HashMap::new(),
    };
    for step in steps {
        match step["op"].as_str() {
            Some("audit_topology_pair") => {
                let key = format!(
                    "{}|{}",
                    step["args"]["source"].as_str().unwrap_or_default(),
                    step["args"]["output"].as_str().unwrap_or_default()
                );
                replay.golden_pairs.insert(key, step["return_value"].clone());
            }
            Some("compare_topology_reports_synthetic") => {
                let args = &step["args"];
                replay.synthetic.insert(
                    args["case"].as_str().unwrap_or_default().to_string(),
                    (
                        args["source"].clone(),
                        args["output"].clone(),
                        step["return_value"].clone(),
                    ),
                );
            }
            _ => {}
        }
    }

    let mut failures = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if let Err(message) = replay.replay(step) {
            failures.push(format!("step {index} {}: {message}", step["op"]));
        }
    }
    let passed = steps.len() - failures.len();
    assert!(
        failures.is_empty(),
        "{passed}/{} topology steps passed\n{}",
        steps.len(),
        failures.join("\n")
    );
    assert_eq!(steps.len(), 74);
}
