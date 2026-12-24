//! FO76 to FO4 map-marker icon injection: a deterministic build over a caller-supplied marker table.
//!
//! The `(fo76_type, fo4_byte, symbol)` table is owned by `esp_authoring_core` (`FO76_CUSTOM_ICONS` plus
//! `fo4_marker_export_name`). This crate does not depend on it: the caller builds the [`MarkerIcon`] rows so the
//! schema enum, the injected SWF symbols and the F4SE hook all derive from one source. The injector uses a
//! fixed character-id offset, sorted closure order and fixed zlib parameters, so identical inputs give
//! byte-identical output.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::types::Res;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerIcon {
    pub fo76_type: u16,
    pub fo4_byte: u8,
    /// SymbolClass export name in FO76's `mapmarkerlibrary.swf`.
    pub source_symbol: String,
    /// SymbolClass export name registered in FO4 (the F4SE hook key).
    pub symbol: String,
}

/// Sort a table by FO4 byte, the canonical order.
pub fn sorted_by_fo4_byte(mut table: Vec<MarkerIcon>) -> Vec<MarkerIcon> {
    table.sort_by_key(|m| m.fo4_byte);
    table
}

/// Source symbols from the table that the FO76 library lacks: a drift check
/// before injection.
pub fn missing_source_symbols(fo76_lib: &[u8], table: &[MarkerIcon]) -> Res<Vec<String>> {
    let present: HashSet<String> = crate::list_symbols(fo76_lib)?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    Ok(table
        .iter()
        .filter(|m| !present.contains(&m.source_symbol))
        .map(|m| m.source_symbol.clone())
        .collect())
}

/// For each canonical FO4 export name, whether an AS3 identifier of that name is
/// already in the SWF's ABC string pool (it already has a backing class).
pub fn abc_class_name_presence(fo4_swf: &[u8], table: &[MarkerIcon]) -> Res<Vec<(String, bool)>> {
    let mut strings: HashSet<String> = HashSet::new();
    for pool in crate::abc_string_pools(fo4_swf)? {
        strings.extend(pool.6);
    }
    let mut out: Vec<(String, bool)> = Vec::new();
    for m in table {
        let present = strings.contains(&m.symbol);
        match out.iter_mut().find(|(name, _)| *name == m.symbol) {
            Some(slot) => slot.1 = present,
            None => out.push((m.symbol.clone(), present)),
        }
    }
    Ok(out)
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The `marker_injection.json` text: the byte->symbol map the F4SE hook reads
/// and the injected SWF names, indented two spaces.
pub fn marker_sidecar(table: &[MarkerIcon], swfs: &[String]) -> String {
    let mut out = String::from("{\n");
    if table.is_empty() {
        out.push_str("  \"markers\": [],\n");
    } else {
        out.push_str("  \"markers\": [\n");
        for (i, m) in table.iter().enumerate() {
            let _ = write!(
                out,
                "    {{\n      \"fo76_type\": {},\n      \"fo4_byte\": {},\n      \"symbol\": {},\n      \"source_symbol\": {}\n    }}{}\n",
                m.fo76_type,
                m.fo4_byte,
                json_string(&m.symbol),
                json_string(&m.source_symbol),
                if i + 1 < table.len() { "," } else { "" }
            );
        }
        out.push_str("  ],\n");
    }
    if swfs.is_empty() {
        out.push_str("  \"swfs\": []\n");
    } else {
        out.push_str("  \"swfs\": [\n");
        let rows: Vec<String> = swfs.iter().map(|s| format!("    {}", json_string(s))).collect();
        out.push_str(&rows.join(",\n"));
        out.push_str("\n  ]\n");
    }
    out.push('}');
    out
}

pub fn write_marker_sidecar(out_path: &Path, table: &[MarkerIcon], swfs: &[String]) -> Res<PathBuf> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(out_path, marker_sidecar(table, swfs))
        .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(out_path.to_path_buf())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedSwf {
    pub name: String,
    pub in_bytes: usize,
    pub out_bytes: usize,
    pub symbols_added: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerBuild {
    pub symbols: usize,
    pub swfs: Vec<InjectedSwf>,
    pub sidecar: PathBuf,
}

/// Inject every table symbol from the FO76 library into each FO4 menu SWF and
/// write the `marker_injection.json` sidecar. Fails if the FO76 library lacks a
/// canonical symbol or a target SWF has no SymbolClass tag.
pub fn build_marker_swfs(
    fo76_lib: &Path,
    fo4_swfs: &[PathBuf],
    out_dir: &Path,
    table: &[MarkerIcon],
) -> Res<MarkerBuild> {
    let read = |p: &Path| source_vfs::read(p).map_err(|e| format!("read {}: {e}", p.display()));
    let pairs: Vec<(String, String)> = table
        .iter()
        .map(|m| (m.source_symbol.clone(), m.symbol.clone()))
        .collect();

    let src = read(fo76_lib)?;
    let missing = missing_source_symbols(&src, table)?;
    if !missing.is_empty() {
        return Err(format!(
            "FO76 library {} is missing {} marker symbol(s): {}",
            fo76_lib.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()),
            missing.len(),
            missing.join(", ")
        ));
    }

    std::fs::create_dir_all(out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    let mut results = Vec::new();
    for swf in fo4_swfs {
        let dst = read(swf)?;
        let injected = crate::inject_symbols_renamed_into(&src, &dst, &pairs)?;
        let name = swf.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let out_path = out_dir.join(&name);
        std::fs::write(&out_path, &injected).map_err(|e| format!("write {}: {e}", out_path.display()))?;
        results.push(InjectedSwf {
            name,
            in_bytes: dst.len(),
            out_bytes: injected.len(),
            symbols_added: pairs.len(),
        });
    }

    let names: Vec<String> = results.iter().map(|r| r.name.clone()).collect();
    let sidecar = write_marker_sidecar(&out_dir.join("marker_injection.json"), table, &names)?;
    Ok(MarkerBuild { symbols: pairs.len(), swfs: results, sidecar })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon(t: u16, b: u8, name: &str) -> MarkerIcon {
        MarkerIcon { fo76_type: t, fo4_byte: b, source_symbol: name.into(), symbol: format!("{name}FO4") }
    }

    #[test]
    fn sidecar_matches_indented_json_layout() {
        let table = vec![icon(64, 81, "TrainStationMarker")];
        let text = marker_sidecar(&table, &["a.swf".to_string()]);
        assert_eq!(
            text,
            "{\n  \"markers\": [\n    {\n      \"fo76_type\": 64,\n      \"fo4_byte\": 81,\n      \"symbol\": \"TrainStationMarkerFO4\",\n      \"source_symbol\": \"TrainStationMarker\"\n    }\n  ],\n  \"swfs\": [\n    \"a.swf\"\n  ]\n}"
        );
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
        assert_eq!(marker_sidecar(&[], &[]), "{\n  \"markers\": [],\n  \"swfs\": []\n}");
    }
}
