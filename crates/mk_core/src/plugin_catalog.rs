//! Path and FormKey formatting for Tales per-plugin catalogs.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const ROOT: &str = "F4SE/Plugins/B21_TalesFromAppalachia";

/// `F4SE/Plugins/B21_TalesFromAppalachia/<feature>/<plugin>.json`, relative to the output root.
pub fn catalog_path(feature: &str, plugin: &str) -> PathBuf {
    PathBuf::from(ROOT).join(feature).join(format!("{plugin}.json"))
}

/// `F4SE/Plugins/<owner>/<feature>/<plugin>.json`: a catalog read by another mod, such as the standalone
/// B21 mods split out of Tales.
pub fn owned_catalog_path(owner: &str, feature: &str, plugin: &str) -> PathBuf {
    PathBuf::from("F4SE/Plugins").join(owner).join(feature).join(format!("{plugin}.json"))
}

/// `Plugin.esm:XXXXXX`; six uppercase hex digits up to 0xFFFFFF, else eight.
pub fn form_key(plugin: &str, object_id: u32) -> String {
    if object_id <= 0xFF_FFFF {
        format!("{plugin}:{object_id:06X}")
    } else {
        format!("{plugin}:{object_id:08X}")
    }
}

/// ASCII-only lowercase; non-ASCII characters are kept as-is.
pub fn lower(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii() { c.to_ascii_lowercase() } else { c }).collect()
}

/// (lowercased plugin, id) for `Plugin.ext:HEX`, else None.
pub fn parse_form_key(text: &str) -> Option<(String, u32)> {
    if text.matches(':').count() != 1 {
        return None;
    }
    let (plugin, hex) = text.split_once(':')?;
    if plugin.is_empty() || hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let dot = plugin.rfind('.')?;
    if dot == 0 || dot == plugin.len() - 1 || plugin.chars().any(char::is_whitespace) {
        return None;
    }
    let id = u32::from_str_radix(hex, 16).ok()?;
    (id != 0).then(|| (lower(plugin), id))
}

pub const ENVELOPE_VERSION: i64 = 1;

pub fn order_files<'a>(
    file_names: impl IntoIterator<Item = &'a str>,
    active_plugins_in_load_order: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let mut load_index: HashMap<String, usize> = HashMap::new();
    for (index, name) in active_plugins_in_load_order.into_iter().enumerate() {
        load_index.entry(lower(name)).or_insert(index);
    }
    let mut kept: Vec<(usize, &str)> = Vec::new();
    for name in file_names {
        let Some(split) = name.len().checked_sub(5).filter(|&at| at > 0 && name.is_char_boundary(at)) else {
            continue;
        };
        let (stem, extension) = name.split_at(split);
        if lower(extension) != ".json" {
            continue;
        }
        if let Some(&index) = load_index.get(&lower(stem)) {
            kept.push((index, name));
        }
    }
    kept.sort_by_key(|pair| pair.0);
    kept.into_iter().map(|pair| pair.1).collect()
}

/// `key_of(entry, map_key)` -> key or None; `map_key` is "" for array sections.
/// Array items must be objects; map-section values may be any JSON type.
pub fn merge_section(into: &mut Map<String, Value>, section: &Value, key_of: impl Fn(&Value, &str) -> Option<String>) {
    let mut apply = |entry: &Value, map_key: &str| {
        let Some(key) = key_of(entry, map_key) else { return };
        if entry.get("remove") == Some(&Value::Bool(true)) {
            into.shift_remove(&key);
        } else {
            into.insert(key, entry.clone());
        }
    };
    match section {
        Value::Array(items) => items.iter().filter(|entry| entry.is_object()).for_each(|entry| apply(entry, "")),
        Value::Object(map) => map.iter().for_each(|(map_key, entry)| apply(entry, map_key)),
        _ => {}
    }
}

pub fn merge_settings(into: &mut Map<String, Value>, source: &Value) {
    if let Value::Object(map) = source {
        for (key, value) in map {
            into.insert(key.clone(), value.clone());
        }
    }
}

/// Writes the envelope: version, settings (if any), then the remaining sections in given order.
pub fn write_document(feature: &str, plugin: &str, doc: &Map<String, Value>, out_root: &Path) -> io::Result<PathBuf> {
    write_envelope(out_root.join(catalog_path(feature, plugin)), doc)
}

/// `write_document` into another mod's catalog folder (`F4SE/Plugins/<owner>/<feature>/`).
pub fn write_owned_document(
    owner: &str,
    feature: &str,
    plugin: &str,
    doc: &Map<String, Value>,
    out_root: &Path,
) -> io::Result<PathBuf> {
    write_envelope(out_root.join(owned_catalog_path(owner, feature, plugin)), doc)
}

fn write_envelope(path: PathBuf, doc: &Map<String, Value>) -> io::Result<PathBuf> {
    let mut envelope = Map::new();
    envelope.insert("version".into(), doc.get("version").cloned().unwrap_or(Value::from(ENVELOPE_VERSION)));
    if let Some(settings) = doc.get("settings") {
        envelope.insert("settings".into(), settings.clone());
    }
    for (name, value) in doc {
        if !envelope.contains_key(name) {
            envelope.insert(name.clone(), value.clone());
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = crate::py_json::dumps_indent2_unicode(&Value::Object(envelope)) + "\n";
    std::fs::write(&path, text.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CASES: &str = include_str!("test_fixtures/plugin_catalog_cases.json");

    #[test]
    fn form_key_matches_shared_vectors() {
        let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
        let formats = cases["form_key_format"].as_array().unwrap();
        assert!(!formats.is_empty());
        for case in formats {
            let id = u32::try_from(case["id"].as_u64().unwrap()).unwrap();
            assert_eq!(form_key(case["plugin"].as_str().unwrap(), id), case["text"].as_str().unwrap());
        }
    }

    #[test]
    fn parse_form_key_accepts_and_rejects_shared_vectors() {
        assert_eq!(parse_form_key("MyMod.esp:abc123"), Some(("mymod.esp".into(), 11256099)));
        assert_eq!(parse_form_key("Big.esm:0FFFFFFF"), Some(("big.esm".into(), 268435455)));
        assert_eq!(parse_form_key("Fallout4.esm:1"), Some(("fallout4.esm".into(), 1)));
        for bad in [
            "35ADBA:SeventySix.esm", "35ADBA", "0x35ADBA", "SeventySix.esm:0x35ADBA", ":35ADBA", ".esm:35ADBA",
            "SeventySix.esm:", "SeventySix.esm:0", "SeventySix.esm:000000", "SeventySix.esm:XYZ",
            "SeventySix.esm:123456789", "SeventySix:35ADBA", "SeventySix.esm:35ADBA:1", " SeventySix.esm:35ADBA",
            "SeventySix.esm:35ADBA ", "",
        ] {
            assert_eq!(parse_form_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn order_files_keeps_active_json_in_load_order() {
        let out = order_files(["B.esp.json", "a.ESM.json", "c.esp.json", "x.txt", ".json"], ["A.esm", "B.esp"]);
        assert_eq!(out, ["a.ESM.json", "B.esp.json"]);
    }

    #[test]
    fn merge_section_replaces_in_place_and_removes() {
        let mut into = Map::new();
        let by_actor = |entry: &Value, _: &str| entry["a"].as_str().map(str::to_owned);
        merge_section(&mut into, &json!([{"a": "x", "v": 1}, {"a": "y"}, 5]), by_actor);
        merge_section(&mut into, &json!([{"a": "x", "v": 2}, {"a": "y", "remove": true}]), by_actor);
        assert_eq!(Value::Object(into), json!({"x": {"a": "x", "v": 2}}));
        let mut map = Map::new();
        merge_section(&mut map, &json!({"k": 3}), |_, key| Some(key.to_owned()));
        assert_eq!(Value::Object(map), json!({"k": 3}));
    }

    #[test]
    fn write_document_orders_version_settings_then_sections_without_ascii_escape() {
        let dir = tempfile::tempdir().unwrap();
        let doc = json!({"pets": [{"n": "é"}], "settings": {"x": 1.5}}).as_object().unwrap().clone();
        let path = write_document("Pets", "My.esp", &doc, dir.path()).unwrap();
        assert_eq!(path, dir.path().join(catalog_path("Pets", "My.esp")));
        assert_eq!(
            source_vfs::read_to_string(path).unwrap(),
            "{\n  \"version\": 1,\n  \"settings\": {\n    \"x\": 1.5\n  },\n  \"pets\": [\n    {\n      \"n\": \"é\"\n    }\n  ]\n}\n"
        );
    }
}
