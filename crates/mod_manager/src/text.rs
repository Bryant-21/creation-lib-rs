use serde_json::Value;
use unicode_casefold::UnicodeCaseFold;

pub fn fold(value: &str) -> String {
    // Case folding an ASCII string is its ASCII lowercase; scans fold millions of member paths.
    if value.is_ascii() {
        return value.to_ascii_lowercase();
    }
    value.case_fold().collect()
}

/// `fold(a).cmp(&fold(b))`, allocating only once a non-ASCII byte is reached.
pub fn cmp_folded(a: &str, b: &str) -> std::cmp::Ordering {
    for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes()) {
        if !x.is_ascii() || !y.is_ascii() {
            return fold(a).cmp(&fold(b));
        }
        match x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase()) {
            std::cmp::Ordering::Equal => {}
            unequal => return unequal,
        }
    }
    // A folded char is never empty, so the longer string folds longer.
    a.len().cmp(&b.len())
}

/// String field of a JSON object, `""` when absent or not a string.
pub fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    #[test]
    fn cmp_folded_agrees_with_folding() {
        let words = ["", "a", "A", "ab", "a/b", "A b", "a.b", "Ärger", "ärger", "ärgerA", "STRASSE", "straße", "z", "Ω", "ω"];
        for a in words {
            for b in words {
                assert_eq!(cmp_folded(a, b), fold(a).cmp(&fold(b)), "{a:?} {b:?}");
            }
        }
    }
}
