//! Python-compatible serialization: `json.dumps(indent=2)` variants (ASCII-only or not), the CLI's
//! `Style`-driven `dumps(ensure_ascii=False)`, and `str()`/`repr()`. serde_json's own writers differ
//! on float exponents and key sorting, and settings files must re-save byte-equal.

use serde_json::{Number, Value};
use std::fmt::Write;

pub struct Style {
    pub indent: Option<usize>,
    pub item_sep: &'static str,
    pub key_sep: &'static str,
    pub sort_keys: bool,
}

pub const COMPACT: Style = Style { indent: None, item_sep: ",", key_sep: ":", sort_keys: false };
pub const PRETTY: Style = Style { indent: Some(2), item_sep: ",", key_sep: ": ", sort_keys: false };
const PRETTY_SORTED: Style = Style { indent: Some(2), item_sep: ",", key_sep: ": ", sort_keys: true };
/// Python's bare `json.dumps(sort_keys=True)`; used as the stable group-by key.
pub const DEFAULT_SORTED: Style = Style { indent: None, item_sep: ", ", key_sep: ": ", sort_keys: true };

pub fn dumps_indent2(value: &Value) -> String {
    dumps_with(value, &PRETTY, true)
}

/// `json.dumps(value, indent=2, sort_keys=True)`: object keys ordered by code point.
pub fn dumps_indent2_sorted(value: &Value) -> String {
    dumps_with(value, &PRETTY_SORTED, true)
}

/// `json.dumps(value, indent=2, ensure_ascii=False)`: non-ASCII characters are written as-is.
pub fn dumps_indent2_unicode(value: &Value) -> String {
    dumps_with(value, &PRETTY, false)
}

/// `json.dumps(value, ensure_ascii=False)` with the given separators.
pub fn dumps(value: &Value, style: &Style) -> String {
    dumps_with(value, style, false)
}

/// `json.dumps(value)` (default `ensure_ascii=True`) with the given separators, e.g. `COMPACT` for
/// `separators=(",", ":")`.
pub fn dumps_ascii(value: &Value, style: &Style) -> String {
    dumps_with(value, style, true)
}

fn dumps_with(value: &Value, style: &Style, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, style, 0, ensure_ascii);
    out
}

fn write_value(out: &mut String, value: &Value, style: &Style, depth: usize, ascii: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_repr(n)),
        Value::String(s) => write_string(out, s, ascii),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                separator(out, style, depth + 1, i == 0);
                write_value(out, item, style, depth + 1, ascii);
            }
            close(out, style, depth, ']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            let mut entries: Vec<_> = map.iter().collect();
            if style.sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (key, item)) in entries.into_iter().enumerate() {
                separator(out, style, depth + 1, i == 0);
                write_string(out, key, ascii);
                out.push_str(style.key_sep);
                write_value(out, item, style, depth + 1, ascii);
            }
            close(out, style, depth, '}');
        }
    }
}

fn separator(out: &mut String, style: &Style, depth: usize, first: bool) {
    if !first {
        out.push_str(style.item_sep);
    }
    if let Some(width) = style.indent {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', width * depth));
    }
}

fn close(out: &mut String, style: &Style, depth: usize, bracket: char) {
    if let Some(width) = style.indent {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', width * depth));
    }
    out.push(bracket);
}

fn write_string(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ensure_ascii && (c as u32) > 0x7e) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn number_repr(n: &Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(0.0))
    }
}

/// CPython `float.__repr__`: shortest round-trip digits, exponent as `e+16` / `e-05`.
pub fn float_repr(value: f64) -> String {
    if !value.is_finite() || value == 0.0 {
        return format!("{value:?}");
    }
    let (mut digits, exp10) = shortest_digits(value.abs());
    // Gay's dtoa breaks an exact tie between two shortest candidates toward the even digit; Rust rounds it up.
    let n = digits.len();
    let longer = format!("{:.*e}", n, value.abs());
    let (longer_mantissa, longer_exp) = longer.split_once('e').unwrap();
    let longer_digits: String = longer_mantissa.chars().filter(|c| *c != '.').collect();
    if longer_digits.ends_with('5') && longer_exp.parse::<i32>() == Ok(exp10) {
        let exact = format!("{:.800e}", value.abs());
        let exact_digits: String = exact.split_once('e').unwrap().0.chars().filter(|c| *c != '.').collect();
        let is_tie = exact_digits[n + 1..].bytes().all(|b| b == b'0');
        let truncated = &longer_digits[..n];
        let last_even = (truncated.as_bytes()[n - 1] - b'0') % 2 == 0;
        let candidate = format!("{}e{exp10}", digits_with_point(truncated));
        if is_tie && last_even && truncated != digits && candidate.parse::<f64>() == Ok(value.abs()) {
            digits = truncated.to_string();
        }
    }
    let sign = if value < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exp10) {
        let point = exp10 + 1;
        let body = if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if digits.len() as i32 <= point {
            format!("{digits}{}.0", "0".repeat((point as usize) - digits.len()))
        } else {
            format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
        };
        return format!("{sign}{body}");
    }
    let mantissa = digits_with_point(&digits);
    let mantissa = mantissa.strip_suffix(".0").map_or(mantissa.as_str(), |m| m);
    format!("{sign}{mantissa}e{}{:02}", if exp10 < 0 { '-' } else { '+' }, exp10.abs())
}

fn shortest_digits(positive: f64) -> (String, i32) {
    let text = format!("{positive:e}");
    let (mantissa, exponent) = text.split_once('e').unwrap();
    (mantissa.chars().filter(|c| *c != '.').collect(), exponent.parse().unwrap())
}

fn digits_with_point(digits: &str) -> String {
    if digits.len() == 1 { format!("{digits}.0") } else { format!("{}.{}", &digits[..1], &digits[1..]) }
}

/// Python `str(value)` of the object json.loads would have produced.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => number_repr(n),
        Value::String(s) => py_repr_str(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter().map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}

pub fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn styles_and_repr_match_python() {
        let v = json!({"b": [1, {"x": "é\n"}], "a": {}, "c": []});
        assert_eq!(dumps(&v, &COMPACT), r#"{"b":[1,{"x":"é\n"}],"a":{},"c":[]}"#);
        assert_eq!(dumps(&v, &DEFAULT_SORTED), r#"{"a": {}, "b": [1, {"x": "é\n"}], "c": []}"#);
        assert_eq!(py_repr(&json!({"a": [true, null, "it's"]})), r#"{'a': [True, None, "it's"]}"#);
        assert_eq!(dumps_ascii(&v, &COMPACT), r#"{"b":[1,{"x":"\u00e9\n"}],"a":{},"c":[]}"#);
    }

    #[test]
    fn layout_matches_cpython() {
        let v = json!({"a": [], "b": {}, "c": [1, 2.0, "x"], "d": {"e": null}});
        assert_eq!(
            dumps_indent2(&v),
            "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    2.0,\n    \"x\"\n  ],\n  \"d\": {\n    \"e\": null\n  }\n}"
        );
    }

    #[test]
    fn sorted_keys_match_cpython_code_point_order() {
        let mut map = serde_json::Map::new();
        for (key, n) in [("b", 1), ("\u{ff5e}", 2), ("\u{1f600}", 3), ("\u{e9}", 4), ("", 5), ("a", 6)] {
            map.insert(key.to_string(), json!(n));
        }
        map.insert("A".to_string(), json!({"z": [1, {"y": 1, "x": 2}], "A": 0}));
        assert_eq!(
            dumps_indent2_sorted(&Value::Object(map)),
            "{\n  \"\": 5,\n  \"A\": {\n    \"A\": 0,\n    \"z\": [\n      1,\n      {\n        \"x\": 2,\n        \"y\": 1\n      }\n    ]\n  },\n  \"a\": 6,\n  \"b\": 1,\n  \"\\u00e9\": 4,\n  \"\\uff5e\": 2,\n  \"\\ud83d\\ude00\": 3\n}"
        );
    }

    #[test]
    fn strings_escape_like_ensure_ascii() {
        assert_eq!(dumps_indent2(&json!("caf\u{e9} \u{1f600}\n\u{7f}")), "\"caf\\u00e9 \\ud83d\\ude00\\n\\u007f\"");
    }

    #[test]
    fn ascii_variant_escapes_del_and_line_separators() {
        assert_eq!(dumps_indent2(&json!("a\u{2028}b\u{2029}c")), "\"a\\u2028b\\u2029c\"");
        assert_eq!(dumps_indent2(&json!("\u{7e}\u{7f}")), "\"~\\u007f\"");
    }

    #[test]
    fn unicode_variant_keeps_non_ascii_and_escapes_controls() {
        let v = json!({"k": "caf\u{e9} \u{1f600}\n\"\\\u{1}"});
        assert_eq!(
            dumps_indent2_unicode(&v),
            "{\n  \"k\": \"caf\u{e9} \u{1f600}\\n\\\"\\\\\\u0001\"\n}"
        );
    }

    #[test]
    fn unicode_variant_keeps_del_and_line_separators_raw() {
        assert_eq!(dumps_indent2_unicode(&json!("\u{7f}")), "\"\u{7f}\"");
        assert_eq!(dumps_indent2_unicode(&json!("a\u{2028}b\u{2029}")), "\"a\u{2028}b\u{2029}\"");
    }

    #[test]
    fn unicode_variant_floats_use_repr() {
        assert_eq!(dumps_indent2_unicode(&json!([1e16, 2.0, 1e-5])), "[\n  1e+16,\n  2.0,\n  1e-05\n]");
    }

    #[test]
    fn float_repr_matches_cpython_table() {
        // (f64 bits, CPython repr) pairs generated with CPython 3; includes exact ties and f32-derived values.
        let table: &[(u64, &str)] = &[
        (0xc050a9b280000000, "-66.65151977539062"),
        (0xc050a9b280000000, "-66.65151977539062"),
        (0x3fb999999999999a, "0.1"),
        (0x4341c37937e08000, "1e+16"),
        (0x3ee4f8b588e368f1, "1e-05"),
        (0x8000000000000000, "-0.0"),
        (0x0000000000000001, "5e-324"),
        (0x7fefffffffffffff, "1.7976931348623157e+308"),
        (0x0010000000000000, "2.2250738585072014e-308"),
        (0x430c6bf526340000, "1000000000000000.0"),
        (0x437b69b4ba630f35, "1.2345678901234568e+17"),
        (0x3f1a36e2eb1c432d, "0.0001"),
        (0x3ee9e0fcaf9380fc, "1.234e-05"),
        (0x3e8421f5f40d8376, "1.5e-07"),
        (0x4340000000000000, "9007199254740992.0"),
        (0x0000000000000003, "1.5e-323"),
        (0x3fb99999a0000000, "0.10000000149011612"),
        (0x4060db8da0000000, "134.8610382080078"),
        (0xc01fd95240000000, "-7.962227821350098"),
        (0x47efffffe0000000, "3.4028234663852886e+38"),
        (0x3810000000000000, "1.1754943508222875e-38"),
        (0x36a0000000000000, "1.401298464324817e-45"),
        (0x4004000000000000, "2.5"),
        (0x3fe0000000000000, "0.5"),
        (0x4480f0cf064dd592, "1e+22"),
        (0x44b52d02c7e14af6, "1e+23"),
        (0x44b52d02c7e14af6, "1e+23"),
        (0x4011666666666666, "4.35"),
        (0x3fd3333333333333, "0.3"),
        (0x4005666666666666, "2.675"),
        (0x4170000000000000, "16777216.0"),
        (0x3fd5555560000000, "0.3333333432674408"),
        (0x405edd2f20000000, "123.45600128173828"),
        (0x4202a05f20000000, "10000000000.0"),
        ];
        for (bits, expected) in table {
            assert_eq!(float_repr(f64::from_bits(*bits)), *expected, "bits {bits:#018x}");
        }
    }

    /// Set MK_FLOAT_REPR_FILE to a file of `<hex bits> <repr>` lines generated by CPython.
    #[test]
    fn float_repr_matches_cpython_random_file() {
        let Ok(path) = std::env::var("MK_FLOAT_REPR_FILE") else { return };
        let text = source_vfs::read_to_string(path).unwrap();
        let mismatches: Vec<_> = text
            .lines()
            .filter_map(|line| {
                let (bits, expected) = line.split_once(' ')?;
                let got = float_repr(f64::from_bits(u64::from_str_radix(bits, 16).unwrap()));
                (got != expected).then(|| format!("{bits}: got {got} want {expected}"))
            })
            .collect();
        assert!(mismatches.is_empty(), "{} mismatches, first: {:?}", mismatches.len(), &mismatches[..mismatches.len().min(5)]);
    }
}
