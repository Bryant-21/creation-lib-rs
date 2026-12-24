//! Record-by-record plugin comparison through `esp_authoring_core`. A record is identified by
//! signature and FormID (the n-th duplicate pairs with the n-th duplicate). Its bytes are its
//! flags plus each subrecord's signature and decoded data, so compressed and uncompressed
//! encodings of the same record compare equal.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use esp_authoring_core::plugin_runtime::{ParsedItem, ParsedPlugin, ParsedRecord, parse_plugin_file};

use crate::error::ParityError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordDiffKind {
    OnlyInExpected,
    OnlyInActual,
    /// Human-readable detail, e.g. `flags 0x00000001 -> 0x00000000` or `subrecord DATA differs`.
    Changed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordDiff {
    pub signature: String,
    pub form_id: u32,
    pub kind: RecordDiffKind,
}

impl fmt::Display for RecordDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = format!("{}:{:08X}", self.signature, self.form_id);
        match &self.kind {
            RecordDiffKind::OnlyInExpected => write!(f, "{id}: only in expected"),
            RecordDiffKind::OnlyInActual => write!(f, "{id}: only in actual"),
            RecordDiffKind::Changed(detail) => write!(f, "{id}: {detail}"),
        }
    }
}

pub fn diff_plugins(expected: &Path, actual: &Path) -> Result<Vec<RecordDiff>, ParityError> {
    let exp = load(expected)?;
    let act = load(actual)?;
    Ok(diff_parsed(&exp, &act))
}

pub fn diff_parsed(expected: &ParsedPlugin, actual: &ParsedPlugin) -> Vec<RecordDiff> {
    let exp = index_records(&expected.root_items);
    let act = index_records(&actual.root_items);
    let keys: std::collections::BTreeSet<&Key> = exp.keys().chain(act.keys()).collect();

    let mut out = Vec::new();
    for key in keys {
        let kind = match (exp.get(key), act.get(key)) {
            (Some(_), None) => RecordDiffKind::OnlyInExpected,
            (None, Some(_)) => RecordDiffKind::OnlyInActual,
            (Some(e), Some(a)) => match describe_change(e, a) {
                Some(detail) => RecordDiffKind::Changed(detail),
                None => continue,
            },
            (None, None) => continue,
        };
        out.push(RecordDiff {
            signature: key.0.clone(),
            form_id: key.1,
            kind,
        });
    }
    out
}

/// (signature, FormID, occurrence index among records sharing that pair).
type Key = (String, u32, usize);

fn load(path: &Path) -> Result<ParsedPlugin, ParityError> {
    let path_str = path.to_string_lossy();
    parse_plugin_file(&path_str, None, true).map_err(|error| ParityError::Plugin {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn index_records(items: &[ParsedItem]) -> BTreeMap<Key, &ParsedRecord> {
    let mut flat = Vec::new();
    flatten(items, &mut flat);
    let mut seen: BTreeMap<(String, u32), usize> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for record in flat {
        let pair = (record.signature.to_string(), record.form_id);
        let occurrence = seen.entry(pair.clone()).or_insert(0);
        out.insert((pair.0, pair.1, *occurrence), record);
        *occurrence += 1;
    }
    out
}

fn flatten<'a>(items: &'a [ParsedItem], out: &mut Vec<&'a ParsedRecord>) {
    for item in items {
        match item {
            ParsedItem::Group(group) => flatten(&group.children, out),
            ParsedItem::Record(record) => out.push(record),
        }
    }
}

fn describe_change(expected: &ParsedRecord, actual: &ParsedRecord) -> Option<String> {
    if expected.parse_error.is_some() || actual.parse_error.is_some() {
        return Some(format!(
            "parse error (expected: {:?}, actual: {:?})",
            expected.parse_error, actual.parse_error
        ));
    }
    if expected.flags != actual.flags {
        return Some(format!("flags 0x{:08X} -> 0x{:08X}", expected.flags, actual.flags));
    }
    if expected.subrecords.len() != actual.subrecords.len() {
        return Some(format!(
            "subrecord count {} -> {}",
            expected.subrecords.len(),
            actual.subrecords.len()
        ));
    }
    for (exp_sub, act_sub) in expected.subrecords.iter().zip(&actual.subrecords) {
        if exp_sub.signature != act_sub.signature {
            return Some(format!(
                "subrecord signature {} -> {}",
                exp_sub.signature, act_sub.signature
            ));
        }
        if exp_sub.data != act_sub.data {
            return Some(format!("subrecord {} differs", exp_sub.signature));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use esp_authoring_core::plugin_runtime::{ParsedGroup, ParsedPluginHeader, ParsedSubrecord};

    use super::*;

    fn record(sig: &str, form_id: u32, subs: &[(&str, &[u8])]) -> ParsedRecord {
        ParsedRecord {
            signature: sig.into(),
            form_id,
            flags: 0,
            version_control: 0,
            form_version: None,
            version2: None,
            subrecords: subs
                .iter()
                .map(|(sig, data)| ParsedSubrecord {
                    signature: (*sig).into(),
                    data: Bytes::copy_from_slice(data),
                    semantic_type: None,
                })
                .collect(),
            raw_payload: None,
            parse_error: None,
        }
    }

    fn plugin(items: Vec<ParsedItem>) -> ParsedPlugin {
        ParsedPlugin {
            plugin_name: "test.esp".to_string(),
            file_path: String::new(),
            header_size: 0,
            header: ParsedPluginHeader {
                version: 1.0,
                num_records: 0,
                next_object_id: 0x800,
                author: String::new(),
                description: String::new(),
                masters: Vec::new(),
                master_sizes: Vec::new(),
                overridden_forms: Vec::new(),
                flags: 0,
                extra_subrecords: Vec::new(),
                version_control: 0,
                form_version: None,
                version2: None,
                hedr_raw: None,
                raw_subrecords: Vec::new(),
            },
            root_items: items,
            game: None,
        }
    }

    fn item(record: ParsedRecord) -> ParsedItem {
        ParsedItem::Record(record)
    }

    fn weapon(edid: &[u8]) -> ParsedItem {
        item(record("WEAP", 0x800, &[("EDID", edid)]))
    }

    #[test]
    fn changed_subrecord_data_is_reported() {
        let diffs = diff_parsed(&plugin(vec![weapon(b"Pistol\0")]), &plugin(vec![weapon(b"Rifle\0")]));
        assert_eq!(
            diffs,
            vec![RecordDiff {
                signature: "WEAP".to_string(),
                form_id: 0x800,
                kind: RecordDiffKind::Changed("subrecord EDID differs".to_string()),
            }]
        );
    }

    #[test]
    fn flag_and_subrecord_count_changes_are_described() {
        let mut flagged = record("WEAP", 0x800, &[("EDID", b"x")]);
        flagged.flags = 1;
        let diffs = diff_parsed(&plugin(vec![weapon(b"x")]), &plugin(vec![item(flagged)]));
        assert_eq!(diffs[0].kind, RecordDiffKind::Changed("flags 0x00000000 -> 0x00000001".to_string()));

        let extra = record("WEAP", 0x800, &[("EDID", b"x"), ("FULL", b"y")]);
        let diffs = diff_parsed(&plugin(vec![weapon(b"x")]), &plugin(vec![item(extra)]));
        assert_eq!(diffs[0].kind, RecordDiffKind::Changed("subrecord count 1 -> 2".to_string()));
    }

    #[test]
    fn records_only_on_one_side_are_reported() {
        let expected = plugin(vec![weapon(b"x")]);
        let actual = plugin(vec![item(record("ARMO", 0x801, &[]))]);
        let diffs = diff_parsed(&expected, &actual);
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0].to_string(), "ARMO:00000801: only in actual");
        assert_eq!(diffs[1].to_string(), "WEAP:00000800: only in expected");
    }

    #[test]
    fn records_inside_nested_groups_are_compared() {
        let nested = |edid: &[u8]| {
            ParsedItem::Group(ParsedGroup {
                label: *b"WEAP",
                group_type: 0,
                tail: Bytes::new(),
                children: vec![ParsedItem::Group(ParsedGroup {
                    label: *b"WEAP",
                    group_type: 0,
                    tail: Bytes::new(),
                    children: vec![weapon(edid)],
                })],
            })
        };
        assert!(diff_parsed(&plugin(vec![nested(b"x")]), &plugin(vec![nested(b"x")])).is_empty());
        let diffs = diff_parsed(&plugin(vec![nested(b"x")]), &plugin(vec![nested(b"y")]));
        assert_eq!(diffs.len(), 1);
    }

    #[test]
    fn duplicate_form_ids_pair_by_occurrence() {
        let expected = plugin(vec![weapon(b"x"), weapon(b"x")]);
        let actual = plugin(vec![weapon(b"x")]);
        let diffs = diff_parsed(&expected, &actual);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].kind, RecordDiffKind::OnlyInExpected);
    }

    fn subrecord(sig: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = sig.to_vec();
        out.extend((data.len() as u16).to_le_bytes());
        out.extend(data);
        out
    }

    fn record_bytes(sig: &[u8; 4], form_id: u32, subs: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = subs.concat();
        let mut out = sig.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(form_id.to_le_bytes());
        out.extend([0u8; 8]);
        out.extend(body);
        out
    }

    fn plugin_file(weapon_edid: &[u8]) -> Vec<u8> {
        let mut hedr = 1.0f32.to_le_bytes().to_vec();
        hedr.extend(1u32.to_le_bytes());
        hedr.extend(0x800u32.to_le_bytes());
        let tes4 = record_bytes(b"TES4", 0, &[subrecord(b"HEDR", &hedr)]);
        let weapon = record_bytes(b"WEAP", 0x800, &[subrecord(b"EDID", weapon_edid)]);
        let mut group = b"GRUP".to_vec();
        group.extend(((24 + weapon.len()) as u32).to_le_bytes());
        group.extend(b"WEAP");
        group.extend([0u8; 12]);
        group.extend(weapon);
        [tes4, group].concat()
    }

    #[test]
    fn diff_plugins_reads_files_and_reports_changed_record() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.esp"), dir.path().join("b.esp"));
        std::fs::write(&a, plugin_file(b"Pistol\0")).unwrap();
        std::fs::write(&b, plugin_file(b"Rifle\0")).unwrap();
        assert!(diff_plugins(&a, &a).unwrap().is_empty());
        let diffs = diff_plugins(&a, &b).unwrap();
        assert_eq!(diffs.len(), 1, "{diffs:?}");
        assert_eq!(diffs[0].to_string(), "WEAP:00000800: subrecord EDID differs");
    }
}
