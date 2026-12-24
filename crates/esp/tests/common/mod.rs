#![allow(dead_code)]

use std::path::PathBuf;

pub mod replay;

use serde_json::Value;

/// `<MK_PARITY_DIR>/c13`, or `None` when the env var is unset (parity tests then skip).
pub fn parity_dir() -> Option<PathBuf> {
    std::env::var_os("MK_PARITY_DIR").map(|root| PathBuf::from(root).join("c13"))
}

pub fn hex_decode(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap_or_else(|err| panic!("bad golden hex {text:?}: {err}"))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// Parsed-JSON comparison: numbers match within 1e-9 relative, everything else exactly.
/// Returns the path and values of the first mismatch.
pub fn json_mismatch(expected: &Value, actual: &Value) -> Option<String> {
    json_mismatch_at("$", expected, actual)
}

fn json_mismatch_at(path: &str, expected: &Value, actual: &Value) -> Option<String> {
    match (expected, actual) {
        (Value::Number(x), Value::Number(y)) => {
            let close = matches!((x.as_f64(), y.as_f64()),
                (Some(p), Some(q)) if (p - q).abs() <= 1e-9 * p.abs().max(q.abs()).max(1.0));
            (!close && x != y).then(|| format!("{path}: {expected} != {actual}"))
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(format!("{path}: array length {} != {}", x.len(), y.len()));
            }
            x.iter()
                .zip(y)
                .enumerate()
                .find_map(|(i, (p, q))| json_mismatch_at(&format!("{path}[{i}]"), p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() {
                return Some(format!("{path}: key count {} != {}", x.len(), y.len()));
            }
            x.iter().find_map(|(key, p)| match y.get(key) {
                Some(q) => json_mismatch_at(&format!("{path}.{key}"), p, q),
                None => Some(format!("{path}.{key}: missing in actual")),
            })
        }
        _ => (expected != actual).then(|| format!("{path}: {expected} != {actual}")),
    }
}
