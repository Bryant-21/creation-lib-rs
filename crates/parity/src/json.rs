use std::path::Path;

use serde_json::Value;

use crate::error::ParityError;

/// Path-level differences between two JSON documents, e.g. `$.tables.rows[2].name: expected "a", got "b"`.
/// Empty when the documents are equal.
pub fn json_diff(expected: &Value, actual: &Value) -> Vec<String> {
    let mut out = Vec::new();
    diff_at(expected, actual, "$", &mut out);
    out
}

pub fn compare_json_files(golden: &Path, actual: &Path) -> Result<Vec<String>, ParityError> {
    Ok(json_diff(&read_json(golden)?, &read_json(actual)?))
}

fn read_json(path: &Path) -> Result<Value, ParityError> {
    let text = std::fs::read_to_string(path).map_err(|source| ParityError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| ParityError::Json {
        path: path.to_path_buf(),
        source,
    })
}

fn diff_at(expected: &Value, actual: &Value, path: &str, out: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(exp), Value::Object(act)) => {
            for (key, exp_value) in exp {
                let child = format!("{path}.{key}");
                match act.get(key) {
                    Some(act_value) => diff_at(exp_value, act_value, &child, out),
                    None => out.push(format!("{child}: missing in actual")),
                }
            }
            for key in act.keys().filter(|key| !exp.contains_key(*key)) {
                out.push(format!("{path}.{key}: unexpected in actual"));
            }
        }
        (Value::Array(exp), Value::Array(act)) => {
            if exp.len() != act.len() {
                out.push(format!("{path}: expected {} items, got {}", exp.len(), act.len()));
            }
            for (index, (exp_item, act_item)) in exp.iter().zip(act).enumerate() {
                diff_at(exp_item, act_item, &format!("{path}[{index}]"), out);
            }
        }
        _ if expected == actual => {}
        _ => out.push(format!("{path}: expected {expected}, got {actual}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn value_change_reports_its_path() {
        let exp = json!({"tables": {"rows": [{"name": "a"}, {"name": "b"}]}});
        let act = json!({"tables": {"rows": [{"name": "a"}, {"name": "c"}]}});
        assert_eq!(
            json_diff(&exp, &act),
            vec![r#"$.tables.rows[1].name: expected "b", got "c""#]
        );
    }

    #[test]
    fn missing_and_unexpected_keys_are_reported() {
        let exp = json!({"keep": 1, "gone": 2});
        let act = json!({"keep": 1, "new": 3});
        assert_eq!(
            json_diff(&exp, &act),
            vec!["$.gone: missing in actual", "$.new: unexpected in actual"]
        );
    }

    #[test]
    fn array_length_mismatch_still_diffs_common_prefix() {
        let exp = json!([1, 2, 3]);
        let act = json!([1, 9]);
        assert_eq!(
            json_diff(&exp, &act),
            vec!["$: expected 3 items, got 2", "$[1]: expected 2, got 9"]
        );
    }

    #[test]
    fn compare_json_files_reads_both_sides_and_reports_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let golden = dir.path().join("golden.json");
        let actual = dir.path().join("actual.json");
        std::fs::write(&golden, r#"{"n": 1}"#).unwrap();
        std::fs::write(&actual, r#"{"n": 2}"#).unwrap();
        assert_eq!(compare_json_files(&golden, &actual).unwrap(), vec!["$.n: expected 1, got 2"]);

        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        let err = compare_json_files(&bad, &bad).unwrap_err();
        assert!(matches!(err, ParityError::Json { .. }), "{err}");
    }
}
