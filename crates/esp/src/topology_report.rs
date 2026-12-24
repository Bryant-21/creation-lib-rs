use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::error::{EspError, EspResult};
use crate::topology_audit::audit_plugin_topology;

const CELL_TOPOLOGY_METRICS: &[&str] = &[
    "child_groups",
    "persistent_groups",
    "temporary_groups",
    "visible_distant_groups",
    "land_records",
    "land_in_temporary_group",
    "misplaced_land_records",
    "navm_records",
    "navm_in_temporary_group",
    "misplaced_navm_records",
];

const CELL_SECTION_RECORD_METRICS: &[&str] = &[
    "persistent_records",
    "temporary_records",
    "visible_distant_records",
];

const WORLD_TOPOLOGY_SUMMARY: &[&str] = &[
    "exterior_cells",
    "unique_cell_coordinates",
    "non_exterior_cells",
    "cell_child_groups",
    "persistent_groups",
    "temporary_groups",
    "visible_distant_groups",
    "land_records",
    "navm_records",
    "valid_land_records",
    "valid_navm_records",
];

const WORLD_ANOMALIES: &[&str] = &[
    "duplicate_cell_coordinates",
    "cells_missing_coordinates",
    "cells_missing_child_groups",
    "cells_missing_land",
    "cells_with_duplicate_land",
    "orphan_cell_groups",
    "orphan_land_records",
    "orphan_navm_records",
    "misplaced_land_records",
    "misplaced_navm_records",
];

const PLUGIN_ANOMALIES: &[&str] = &[
    "flat_exterior_cells",
    "flat_land_records",
    "flat_navm_records",
    "duplicate_record_form_ids",
];

const PLUGIN_SUMMARY_LABELS: &[(&str, &str)] = &[
    ("Worldspaces", "worldspaces"),
    ("Exterior cells", "exterior_cells"),
    ("Unique coordinates", "unique_cell_coordinates"),
    ("Persistent groups", "persistent_groups"),
    ("Temporary groups", "temporary_groups"),
    ("LAND records", "land_records"),
    ("LAND in type 9", "valid_land_records"),
    ("NAVM records", "navm_records"),
    ("NAVM in type 9", "valid_navm_records"),
    ("Missing LAND cells", "missing_land_cells"),
    ("Duplicate cell coordinates", "duplicate_cell_coordinates"),
    ("Duplicate LAND cells", "duplicate_land_cells"),
    ("Flat exterior cells", "flat_exterior_cells"),
    ("Flat LAND", "flat_land_records"),
    ("Flat NAVM", "flat_navm_records"),
    ("Orphan LAND", "orphan_land_records"),
    ("Orphan NAVM", "orphan_navm_records"),
    ("Misplaced LAND", "misplaced_land_records"),
    ("Misplaced NAVM", "misplaced_navm_records"),
];

type CellIndex = BTreeMap<(i64, i64), Vec<Value>>;

pub fn audit_topology_pair(
    source: &Path,
    output: &Path,
    source_game: Option<&str>,
    target_game: Option<&str>,
) -> EspResult<Value> {
    let source_report = audit_value(source, source_game)?;
    let output_report = audit_value(output, target_game)?;
    let equality = compare_topology_reports(&source_report, &output_report);
    Ok(json!({
        "schema_version": 1,
        "source": source_report,
        "output": output_report,
        "equality": equality,
    }))
}

fn audit_value(path: &Path, game: Option<&str>) -> EspResult<Value> {
    let report = audit_plugin_topology(path, game).map_err(EspError::runtime)?;
    serde_json::to_value(report)
        .map_err(|error| EspError::runtime(format!("topology report encoding failed: {error}")))
}

pub fn compare_topology_reports(source: &Value, output: &Value) -> Value {
    let source_worlds = world_index(source);
    let output_worlds = world_index(output);
    let mut comparisons = Vec::new();
    let mut missing_worldspaces = Vec::new();
    let mut extra_worldspaces = Vec::new();
    let mut ambiguous_worldspaces = Vec::new();
    let mut missing_cells = 0;
    let mut extra_cells = 0;
    let mut extra_cells_in_matched = 0;
    let mut extra_cells_in_extra = 0;
    let mut changed_cells = 0;
    let mut changed_section_counts = 0;

    let keys: BTreeSet<&String> = source_worlds.keys().chain(output_worlds.keys()).collect();
    for key in keys {
        let source_matches = source_worlds.get(key).map_or(&[][..], Vec::as_slice);
        let output_matches = output_worlds.get(key).map_or(&[][..], Vec::as_slice);
        let Some(first) = source_matches.first().or(output_matches.first()) else {
            continue;
        };
        let identity = world_identity(first);

        if source_matches.len() > 1 || output_matches.len() > 1 {
            ambiguous_worldspaces.push(json!({
                "worldspace": identity,
                "source_count": source_matches.len(),
                "output_count": output_matches.len(),
            }));
            missing_cells += source_matches.iter().map(|world| cells(world).len()).sum::<usize>();
            extra_cells += output_matches.iter().map(|world| cells(world).len()).sum::<usize>();
            continue;
        }

        match (source_matches.first(), output_matches.first()) {
            (Some(source_world), Some(output_world)) => {
                let comparison = compare_worldspace(source_world, output_world);
                missing_cells += list_len(&comparison["missing_cells"]);
                extra_cells += list_len(&comparison["extra_cells"]);
                extra_cells_in_matched += list_len(&comparison["extra_cells"]);
                changed_cells += list_len(&comparison["changed_cells"]);
                changed_section_counts += list_len(&comparison["changed_section_record_counts"]);
                comparisons.push(comparison);
            }
            (None, Some(output_world)) => {
                extra_worldspaces.push(identity);
                extra_cells += cells(output_world).len();
                extra_cells_in_extra += cells(output_world).len();
            }
            (Some(source_world), None) => {
                missing_worldspaces.push(identity);
                missing_cells += cells(source_world).len();
            }
            (None, None) => {}
        }
    }

    let plugin_summary_equal = summary_of(source) == summary_of(output);
    let source_plugin_anomalies = anomaly_counts(source, PLUGIN_ANOMALIES);
    let output_plugin_anomalies = anomaly_counts(output, PLUGIN_ANOMALIES);
    let plugin_anomalies_equal = source_plugin_anomalies == output_plugin_anomalies;
    let matched_worldspaces_equal = missing_worldspaces.is_empty()
        && ambiguous_worldspaces.is_empty()
        && comparisons.iter().all(|comparison| flag(&comparison["equal"]));
    let equal = matched_worldspaces_equal
        && extra_worldspaces.is_empty()
        && plugin_summary_equal
        && plugin_anomalies_equal;

    json!({
        "equal": equal,
        "source_covered": matched_worldspaces_equal,
        "matched_worldspaces_equal": matched_worldspaces_equal,
        "matched_worldspaces": comparisons.len(),
        "missing_worldspaces": missing_worldspaces,
        "extra_worldspaces": extra_worldspaces,
        "ambiguous_worldspaces": ambiguous_worldspaces,
        "missing_cells": missing_cells,
        "extra_cells": extra_cells,
        "extra_cells_in_matched_worldspaces": extra_cells_in_matched,
        "extra_cells_in_extra_worldspaces": extra_cells_in_extra,
        "changed_cells": changed_cells,
        "changed_section_record_counts": changed_section_counts,
        "plugin_summary_equal": plugin_summary_equal,
        "plugin_anomalies_equal": plugin_anomalies_equal,
        "source_plugin_anomalies": source_plugin_anomalies,
        "output_plugin_anomalies": output_plugin_anomalies,
        "worldspaces": comparisons,
    })
}

fn compare_worldspace(source: &Value, output: &Value) -> Value {
    let source_cells = cell_index(source, CELL_TOPOLOGY_METRICS);
    let output_cells = cell_index(output, CELL_TOPOLOGY_METRICS);
    let source_sections = cell_index(source, CELL_SECTION_RECORD_METRICS);
    let output_sections = cell_index(output, CELL_SECTION_RECORD_METRICS);

    let missing_cells: Vec<Value> = source_cells
        .iter()
        .filter(|(coordinate, _)| !output_cells.contains_key(*coordinate))
        .map(|(&(x, y), entries)| json!({"x": x, "y": y, "count": entries.len()}))
        .collect();
    let extra_cells: Vec<Value> = output_cells
        .iter()
        .filter(|(coordinate, _)| !source_cells.contains_key(*coordinate))
        .map(|(&(x, y), entries)| json!({"x": x, "y": y, "count": entries.len()}))
        .collect();
    let changed_cells = changed_coordinates(&source_cells, &output_cells);
    let changed_section_record_counts = changed_coordinates(&source_sections, &output_sections);

    let source_summary = summary_of(source);
    let output_summary = summary_of(output);
    let summary_equal = WORLD_TOPOLOGY_SUMMARY
        .iter()
        .all(|key| value_or_zero(&source_summary, key) == value_or_zero(&output_summary, key));
    let section_record_counts_equal = CELL_SECTION_RECORD_METRICS
        .iter()
        .all(|key| value_or_zero(&source_summary, key) == value_or_zero(&output_summary, key));
    let source_anomalies = anomaly_counts(source, WORLD_ANOMALIES);
    let output_anomalies = anomaly_counts(output, WORLD_ANOMALIES);
    let anomalies_equal = source_anomalies == output_anomalies;
    let equal = missing_cells.is_empty()
        && extra_cells.is_empty()
        && changed_cells.is_empty()
        && summary_equal
        && anomalies_equal;

    json!({
        "worldspace": world_identity(source),
        "equal": equal,
        "source_form_id": source.get("form_id").cloned().unwrap_or(Value::Null),
        "output_form_id": output.get("form_id").cloned().unwrap_or(Value::Null),
        "missing_cells": missing_cells,
        "extra_cells": extra_cells,
        "changed_cells": changed_cells,
        "changed_section_record_counts": changed_section_record_counts,
        "summary_equal": summary_equal,
        "section_record_counts_equal": section_record_counts_equal,
        "anomalies_equal": anomalies_equal,
        "source_anomalies": source_anomalies,
        "output_anomalies": output_anomalies,
    })
}

fn changed_coordinates(source: &CellIndex, output: &CellIndex) -> Vec<Value> {
    source
        .iter()
        .filter_map(|(&(x, y), source_entries)| {
            let output_entries = output.get(&(x, y))?;
            (source_entries != output_entries)
                .then(|| json!({"x": x, "y": y, "source": source_entries, "output": output_entries}))
        })
        .collect()
}

fn cell_index(world: &Value, metrics: &[&str]) -> CellIndex {
    let mut sorted_metrics = metrics.to_vec();
    sorted_metrics.sort_unstable();
    let mut index: CellIndex = BTreeMap::new();
    for cell in cells(world) {
        let coordinate = (int_at(cell, "x"), int_at(cell, "y"));
        let values: Map<String, Value> = sorted_metrics
            .iter()
            .map(|key| ((*key).to_string(), json!(int_at(cell, key))))
            .collect();
        index.entry(coordinate).or_default().push(Value::Object(values));
    }
    for entries in index.values_mut() {
        entries.sort_by_cached_key(|entry| entry.to_string());
    }
    index
}

fn world_index(report: &Value) -> BTreeMap<String, Vec<&Value>> {
    let mut index: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    let worlds = report.get("worldspaces").and_then(Value::as_array);
    for world in worlds.into_iter().flatten() {
        let editor_id = text_at(world, "editor_id").trim();
        let key = if editor_id.is_empty() {
            format!("form:{}", text_at(world, "form_id").to_lowercase())
        } else {
            format!("edid:{}", editor_id.to_lowercase())
        };
        index.entry(key).or_default().push(world);
    }
    index
}

fn world_identity(world: &Value) -> String {
    ["editor_id", "form_id"]
        .iter()
        .map(|key| text_at(world, key))
        .find(|text| !text.is_empty())
        .unwrap_or("<unknown>")
        .to_string()
}

fn anomaly_counts(report: &Value, keys: &[&str]) -> Value {
    let counts: Map<String, Value> = keys
        .iter()
        .map(|key| {
            let count = report
                .get("anomalies")
                .and_then(|anomalies| anomalies.get(key))
                .map_or(0, list_len);
            ((*key).to_string(), json!(count))
        })
        .collect();
    Value::Object(counts)
}

fn summary_of(report: &Value) -> Value {
    report.get("summary").cloned().unwrap_or_else(|| json!({}))
}

fn value_or_zero(summary: &Value, key: &str) -> Value {
    summary.get(key).cloned().unwrap_or_else(|| json!(0))
}

pub fn render_topology_report(report: &Value, fmt: &str) -> EspResult<String> {
    match fmt.to_lowercase().as_str() {
        "json" | "compact" => Ok(report.to_string()),
        "pretty" => serde_json::to_string_pretty(report)
            .map_err(|error| EspError::runtime(format!("topology report encoding failed: {error}"))),
        "markdown" | "table" => Ok(render_markdown(report)),
        _ => Err(EspError::value(format!(
            "Unsupported topology report format: {fmt}"
        ))),
    }
}

fn render_markdown(report: &Value) -> String {
    let source = &report["source"];
    let output = &report["output"];
    let equality = &report["equality"];
    let status = if flag(&equality["equal"]) { "MATCH" } else { "DIFFERENT" };
    let mut lines = vec![
        "# ESP topology audit".to_string(),
        String::new(),
        format!("**Result:** {status}"),
        String::new(),
        format!("- Source: `{}` ({})", plugin_label(source), game_label(source)),
        format!("- Output: `{}` ({})", plugin_label(output), game_label(output)),
        String::new(),
        "## Summary".to_string(),
        String::new(),
        "| Metric | Source | Output |".to_string(),
        "|---|---:|---:|".to_string(),
    ];
    for (label, key) in PLUGIN_SUMMARY_LABELS {
        lines.push(format!(
            "| {label} | {} | {} |",
            summary_count(&source["summary"], key),
            summary_count(&output["summary"], key)
        ));
    }

    let worlds = equality["worldspaces"].as_array().map_or(&[][..], Vec::as_slice);
    lines.extend([
        String::new(),
        "## Source to output".to_string(),
        String::new(),
        format!("- Matched worldspaces: {}", display(&equality["matched_worldspaces"])),
        format!("- Missing worldspaces: {}", list_len(&equality["missing_worldspaces"])),
        format!("- Extra worldspaces: {}", list_len(&equality["extra_worldspaces"])),
        format!("- Missing cell coordinates: {}", display(&equality["missing_cells"])),
        format!("- Extra cell coordinates: {}", display(&equality["extra_cells"])),
        format!(
            "- Extra coordinates in matched worldspaces: {}",
            display(&equality["extra_cells_in_matched_worldspaces"])
        ),
        format!("- Changed cell topology: {}", display(&equality["changed_cells"])),
        format!(
            "- Changed persistent/temporary record counts: {}",
            display(&equality["changed_section_record_counts"])
        ),
        String::new(),
        "| Worldspace | Equal | Missing cells | Extra cells | Changed topology | Changed section counts |"
            .to_string(),
        "|---|:---:|---:|---:|---:|---:|".to_string(),
    ]);
    for world in worlds {
        lines.push(format!(
            "| {} | {} | {} | {} | {} | {} |",
            md_escape(text_at(world, "worldspace")),
            if flag(&world["equal"]) { "yes" } else { "no" },
            list_len(&world["missing_cells"]),
            list_len(&world["extra_cells"]),
            list_len(&world["changed_cells"]),
            list_len(&world["changed_section_record_counts"]),
        ));
    }
    if worlds.is_empty() {
        lines.push("| _none_ | no | 0 | 0 | 0 | 0 |".to_string());
    }

    for world in worlds {
        if flag(&world["equal"]) {
            continue;
        }
        lines.extend([
            String::new(),
            format!("### {}", md_escape(text_at(world, "worldspace"))),
            String::new(),
        ]);
        if list_len(&world["missing_cells"]) > 0 {
            lines.push(format!("- Missing: {}", coordinate_list(&world["missing_cells"])));
        }
        if list_len(&world["extra_cells"]) > 0 {
            lines.push(format!("- Extra: {}", coordinate_list(&world["extra_cells"])));
        }
        if list_len(&world["changed_cells"]) > 0 {
            lines.push(format!("- Changed: {}", coordinate_list(&world["changed_cells"])));
        }
        if list_len(&world["changed_section_record_counts"]) > 0 {
            lines.push(format!(
                "- Persistent/temporary record counts changed: {}",
                coordinate_list(&world["changed_section_record_counts"])
            ));
        }
        if !flag(&world["summary_equal"]) {
            lines.push("- Aggregate worldspace counts differ.".to_string());
        }
        if !flag(&world["anomalies_equal"]) {
            lines.push("- Worldspace anomaly counts differ.".to_string());
        }
    }
    if list_len(&equality["missing_worldspaces"]) > 0 {
        lines.extend([
            String::new(),
            format!("Missing worldspaces: {}", joined_strings(&equality["missing_worldspaces"])),
        ]);
    }
    if list_len(&equality["extra_worldspaces"]) > 0 {
        lines.extend([
            String::new(),
            format!("Extra worldspaces: {}", joined_strings(&equality["extra_worldspaces"])),
        ]);
    }
    if list_len(&equality["ambiguous_worldspaces"]) > 0 {
        let names: Vec<&str> = equality["ambiguous_worldspaces"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| text_at(item, "worldspace"))
            .collect();
        lines.extend([String::new(), format!("Ambiguous worldspaces: {}", names.join(", "))]);
    }
    lines.join("\n") + "\n"
}

fn plugin_label(report: &Value) -> String {
    let path = text_at(report, "path");
    let label = if path.is_empty() { text_at(report, "plugin") } else { path };
    md_escape(label)
}

fn game_label(report: &Value) -> &str {
    let game = text_at(report, "game");
    if game.is_empty() { "unspecified" } else { game }
}

fn summary_count(summary: &Value, key: &str) -> String {
    summary.get(key).map_or_else(|| "0".to_string(), display)
}

fn coordinate_list(items: &Value) -> String {
    items
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| format!("({}, {})", display(&item["x"]), display(&item["y"])))
        .collect::<Vec<_>>()
        .join(", ")
}

fn joined_strings(items: &Value) -> String {
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn md_escape(text: &str) -> String {
    text.replace('|', "\\|")
}

fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn cells(world: &Value) -> &[Value] {
    world
        .get("cells")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn list_len(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

fn int_at(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn text_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::audit_topology_pair;
    use std::path::PathBuf;

    #[test]
    fn pair_audit_uses_source_and_target_game_separately() {
        let Some(root) = std::env::var_os("MK_PARITY_DIR") else {
            eprintln!("skipping pair_audit_uses_source_and_target_game_separately: MK_PARITY_DIR unset");
            return;
        };
        let fixtures = PathBuf::from(root).join("c13").join("g4").join("fixtures");
        let pair = audit_topology_pair(
            &fixtures.join("Topo_A.esm"),
            &fixtures.join("Topo_C.esm"),
            Some("fo76"),
            Some("fo4"),
        )
        .expect("pair audit");
        assert_eq!(pair["source"]["game"], "fo76");
        assert_eq!(pair["output"]["game"], "fo4");
    }
}
