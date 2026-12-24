use serde_json::Value;

/// A number, a numeric string (the JSON form), or a bool as 0/1.
pub(super) fn num(v: &Value) -> f32 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0) as f32,
        Value::String(s) => match s.as_str() {
            "true" => 1.0,
            "false" => 0.0,
            s => s.parse().unwrap_or(0.0),
        },
        Value::Bool(b) => f32::from(*b),
        _ => 0.0,
    }
}

pub(super) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

pub(super) fn flag(v: &Value) -> bool {
    num(v) != 0.0
}

pub(super) fn vec3(v: &Value) -> [f32; 3] {
    ["x", "y", "z"].map(|k| v.get(k).map_or(0.0, num))
}

pub(super) fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// A UID as a number or (JSON form) a numeric string.
pub(super) fn uid(v: &Value) -> Option<u32> {
    match v {
        Value::Number(n) => n.as_u64().map(|u| u as u32),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
