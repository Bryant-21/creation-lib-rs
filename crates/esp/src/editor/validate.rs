//! Editor validation (port of `creation_lib/esp/editor/validate.py`).
//!
//! The structural checks and the schema walker already live in [`crate::validate`] / [`crate::validate_walker`]
//! (`validate_plugin_deep_native`); this module reuses them and adds the plugin-level FO4 CK compatibility
//! and circular leveled-list checks, in the same layering.
//! The `udr` category is never emitted by either layer, so it has no golden coverage.

use std::collections::{HashMap, HashSet};

use crate::editor::session::{EditorSession, LoadedPlugin};
use crate::error::{EspError, EspResult};
use crate::plugin_runtime as rt;
use crate::validate::validate_plugin_deep_native;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    fn parse(text: &str) -> EspResult<Self> {
        match text {
            "info" => Ok(Self::Info),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            other => Err(EspError::value(format!("'{other}' is not a valid Severity"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueCategory {
    MissingMaster,
    BrokenReference,
    ParseError,
    Itm,
    Udr,
    CircularList,
    CkCompatibility,
    FieldError,
    DuplicateFormId,
}

impl IssueCategory {
    const ALL: [Self; 9] = [
        Self::MissingMaster,
        Self::BrokenReference,
        Self::ParseError,
        Self::Itm,
        Self::Udr,
        Self::CircularList,
        Self::CkCompatibility,
        Self::FieldError,
        Self::DuplicateFormId,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingMaster => "missing_master",
            Self::BrokenReference => "broken_reference",
            Self::ParseError => "parse_error",
            Self::Itm => "itm",
            Self::Udr => "udr",
            Self::CircularList => "circular_list",
            Self::CkCompatibility => "ck_compatibility",
            Self::FieldError => "field_error",
            Self::DuplicateFormId => "duplicate_form_id",
        }
    }

    fn parse(text: &str) -> Self {
        Self::ALL.into_iter().find(|c| c.as_str() == text).unwrap_or(Self::FieldError)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub severity: Severity,
    pub category: IssueCategory,
    pub plugin_handle: u64,
    pub plugin_name: String,
    pub message: String,
    pub form_id: Option<u32>,
    pub path: Option<String>,
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ValidationReport {
    pub issues: Vec<Issue>,
}

impl ValidationReport {
    pub fn by_category(&self, category: IssueCategory) -> Vec<&Issue> {
        self.issues.iter().filter(|i| i.category == category).collect()
    }

    pub fn len(&self) -> usize {
        self.issues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }
}

type RecordPayload = (String, u32, Vec<(String, Vec<u8>)>);

/// Validates `handle` (default: the active plugin); an unknown handle or empty session yields an empty report.
pub fn validate(session: &EditorSession, handle: Option<u64>) -> EspResult<ValidationReport> {
    let mut report = ValidationReport::default();
    let target = match handle {
        None => session.active(),
        Some(h) => session.get_by_handle(h),
    };
    let Some(target) = target else {
        return Ok(report);
    };
    let load_order: Vec<(u64, String)> = session.plugins().iter().map(|p| (p.handle, p.plugin_name.clone())).collect();
    for (severity, category, plugin_handle, plugin_name, message, form_id, path, signature) in
        validate_plugin_deep_native(target.handle, load_order)?
    {
        report.issues.push(Issue {
            severity: Severity::parse(&severity)?,
            category: IssueCategory::parse(&category),
            plugin_handle,
            plugin_name,
            message,
            form_id,
            path,
            signature,
        });
    }
    let records = rt::plugin_handle_validation_records_native(target.handle)?;
    check_ck_compatibility(target, &mut report, &records);
    check_circular_leveled_lists(target, &mut report, &records);
    if target.game.eq_ignore_ascii_case("fo4") {
        check_dialogue_quest_order(target, &mut report, &records);
        check_leveled_entry_order(target, &mut report, &records);
        check_npc_ck_warnings(target, &mut report, &records);
        for (signature, form_id, editor_id, first) in rt::plugin_handle_duplicate_editor_ids_native(target.handle)? {
            report.issues.push(Issue {
                severity: Severity::Error,
                category: IssueCategory::CkCompatibility,
                plugin_handle: target.handle,
                plugin_name: target.plugin_name.clone(),
                message: format!("CK compatibility: {signature} 0x{form_id:08X} repeats EditorID {editor_id} of 0x{first:08X}"),
                form_id: Some(form_id),
                path: Some(format!("{signature}.EDID")),
                signature: Some("EDID".to_owned()),
            });
        }
        for form_id in rt::plugin_handle_located_world_persistent_cells_native(target.handle)? {
            report.issues.push(Issue {
                severity: Severity::Warning,
                category: IssueCategory::CkCompatibility,
                plugin_handle: target.handle,
                plugin_name: target.plugin_name.clone(),
                message: format!(
                    "CK compatibility: CELL 0x{form_id:08X} is a world persistent cell with XLCN; the CK then reports each of its special refs as missing from that location's Special Ref data"
                ),
                form_id: Some(form_id),
                path: Some("CELL.XLCN".to_owned()),
                signature: Some("XLCN".to_owned()),
            });
        }
    }
    Ok(report)
}

const CK_MAX_SUBRECORD_SIZES: [(&str, &str, usize); 6] = [
    ("FURN", "WBDT", 2),
    ("MOVT", "SPED", 112),
    ("TERM", "WBDT", 2),
    // The schema's Reference+Type struct is xEdit's: ExtraDataList::Load reads the FormID only.
    ("REFR", "XPWR", 4),
    ("PGRE", "XPWR", 4),
    ("PMIS", "XPWR", 4),
];
/// DAMA is an array of (damage type, amount) entries: Fallout4.esm carries several
/// per record, so only the FO4 entry size is fixed (FO76 adds a curve table).
const CK_ENTRY_SIZED_SUBRECORDS: [(&str, &str, usize); 2] = [("ARMO", "DAMA", 8), ("WEAP", "DAMA", 8)];
const CK_EXACT_SUBRECORD_SIZES: [(&str, &str, usize); 1] = [("MGEF", "DATA", 152)];
const FO4_MGEF_ARCHETYPE_OFFSET: usize = 64;
const FO4_MGEF_ARCHETYPE_SIZE: usize = 4;
const FO4_MGEF_MAX_ARCHETYPE: u32 = 49;
pub const FO4_MAX_CONDITION_FUNCTION_ID: u16 = 817;
/// Ids under FO4's max that are blank slots in FO4's function table (the CK indexes them while loading).
pub const FO4_BLANK_CONDITION_FUNCTION_IDS: [u16; 8] = [2, 3, 105, 371, 579, 692, 730, 737];

/// Whether FO4 has a condition function at `id` (`conv_core::fo4` re-exports this for the conversion).
pub fn fo4_condition_function_exists(id: u16) -> bool {
    id <= FO4_MAX_CONDITION_FUNCTION_ID && !FO4_BLANK_CONDITION_FUNCTION_IDS.contains(&id)
}

fn check_ck_compatibility(active: &LoadedPlugin, report: &mut ValidationReport, records: &[RecordPayload]) {
    if !active.game.eq_ignore_ascii_case("fo4") {
        return;
    }
    for (record_sig, form_id, subrecords) in records {
        let record_sig = record_sig.as_str();
        let label = record_label(record_sig, *form_id, subrecords);
        let mut add = |subrecord_sig: &str, path: String, message: String| {
            report.issues.push(Issue {
                severity: Severity::Error,
                category: IssueCategory::CkCompatibility,
                plugin_handle: active.handle,
                plugin_name: active.plugin_name.clone(),
                message,
                form_id: Some(*form_id),
                path: Some(path),
                signature: Some(subrecord_sig.to_owned()),
            });
        };
        for (sub_sig, data) in subrecords {
            let sub_sig = sub_sig.as_str();
            let path = format!("{record_sig}.{sub_sig}");
            if let Some(&(_, _, max)) =
                CK_MAX_SUBRECORD_SIZES.iter().find(|(r, s, _)| *r == record_sig && *s == sub_sig)
                && data.len() > max
            {
                add(sub_sig, path.clone(), format!(
                    "CK compatibility: {label} {sub_sig} is {} bytes; FO4 CK max is {max} bytes", data.len()));
            }
            if let Some(&(_, _, entry)) =
                CK_ENTRY_SIZED_SUBRECORDS.iter().find(|(r, s, _)| *r == record_sig && *s == sub_sig)
                && data.len() % entry != 0
            {
                add(sub_sig, path.clone(), format!(
                    "CK compatibility: {label} {sub_sig} is {} bytes; FO4 CK reads {entry}-byte entries", data.len()));
            }
            if let Some(&(_, _, exact)) =
                CK_EXACT_SUBRECORD_SIZES.iter().find(|(r, s, _)| *r == record_sig && *s == sub_sig)
                && data.len() != exact
            {
                add(sub_sig, path.clone(), format!(
                    "CK compatibility: {label} {sub_sig} is {} bytes; FO4 CK expects {exact} bytes", data.len()));
            }
            if record_sig == "MGEF" && sub_sig == "DATA" {
                let end = FO4_MGEF_ARCHETYPE_OFFSET + FO4_MGEF_ARCHETYPE_SIZE;
                if data.len() < end {
                    add("DATA", "MGEF.DATA+64".into(), format!(
                        "CK compatibility: {label} DATA is {} bytes; FO4 CK needs at least {end} bytes to read Archetype",
                        data.len()));
                } else {
                    let archetype = u32::from_le_bytes(data[FO4_MGEF_ARCHETYPE_OFFSET..end].try_into().unwrap());
                    if archetype > FO4_MGEF_MAX_ARCHETYPE {
                        add("DATA", "MGEF.DATA+64".into(), format!(
                            "CK compatibility: {label} DATA+64 Archetype is 0x{archetype:08X} ({archetype}); FO4 CK max is {FO4_MGEF_MAX_ARCHETYPE}"));
                    }
                }
            }
            if (sub_sig == "CTDA" || sub_sig == "CTDT") && data.len() >= 10 {
                let function_id = u16::from_le_bytes([data[8], data[9]]);
                if function_id > FO4_MAX_CONDITION_FUNCTION_ID {
                    add(sub_sig, format!("{record_sig}.{sub_sig}+8"), format!(
                        "CK compatibility: {label} {sub_sig}+8 condition function id is {function_id}; FO4 CK max is {FO4_MAX_CONDITION_FUNCTION_ID}"));
                } else if !fo4_condition_function_exists(function_id) {
                    add(sub_sig, format!("{record_sig}.{sub_sig}+8"), format!(
                        "CK compatibility: {label} {sub_sig}+8 condition function id {function_id} is a blank FO4 slot"));
                }
            }
        }
        if record_sig == "REFR"
            && let Some((_, count)) = subrecords.iter().find(|(s, _)| s == "XRMR")
            && let Some(&count) = count.first()
        {
            let rows = subrecords.iter().filter(|(s, _)| s == "XLRM").count();
            if usize::from(count) != rows {
                add("XRMR", "REFR.XRMR".into(), format!(
                    "CK compatibility: {label} XRMR counts {count} linked rooms but has {rows} XLRM rows; the next subrecords load as rooms"));
            }
        }
    }
}

/// TESTopic::Load looks its QUST up while reading the DIAL, so the quest must come first in the file: a
/// Quest Children group ahead of its QUST leaves the topic with no quest (and a null deref in the CK on shared infos).
fn check_dialogue_quest_order(active: &LoadedPlugin, report: &mut ValidationReport, records: &[RecordPayload]) {
    let mut quests: HashSet<u32> = HashSet::new();
    for (record_sig, form_id, subrecords) in records {
        if record_sig == "QUST" {
            quests.insert(*form_id);
        } else if record_sig == "DIAL"
            && let Some((_, data)) = subrecords.iter().find(|(s, _)| s == "QNAM")
            && let Ok(quest) = <[u8; 4]>::try_from(data.as_slice()).map(u32::from_le_bytes)
            && quest != 0
            && quest >> 24 == form_id >> 24
            && !quests.contains(&quest)
        {
            report.issues.push(Issue {
                severity: Severity::Error,
                category: IssueCategory::CkCompatibility,
                plugin_handle: active.handle,
                plugin_name: active.plugin_name.clone(),
                message: format!(
                    "CK compatibility: {} QNAM quest 0x{quest:08X} is not loaded before the topic",
                    record_label(record_sig, *form_id, subrecords)
                ),
                form_id: Some(*form_id),
                path: Some("DIAL.QNAM".to_owned()),
                signature: Some("QNAM".to_owned()),
            });
        }
    }
}

fn record_label(record_sig: &str, form_id: u32, subrecords: &[(String, Vec<u8>)]) -> String {
    let editor_id = subrecords.iter().find(|(s, _)| s == "EDID").and_then(|(_, data)| {
        let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
        let text = String::from_utf8_lossy(&data[..end]).into_owned();
        (!text.is_empty()).then_some(text)
    });
    match editor_id {
        Some(eid) => format!("{record_sig} 0x{form_id:08X} {eid}"),
        None => format!("{record_sig} 0x{form_id:08X}"),
    }
}

const LVL_SIGS: [&str; 4] = ["LVLI", "LVLN", "LVLC", "LVSP"];
const LVLO_STRIDE: usize = 12;
const LVLO_FORMID_OFFSET: usize = 4;

fn check_circular_leveled_lists(active: &LoadedPlugin, report: &mut ValidationReport, records: &[RecordPayload]) {
    // Later duplicates replace the entry but keep the first-seen position.
    let mut order: Vec<u32> = Vec::new();
    let mut lvl_records: HashMap<u32, Vec<u32>> = HashMap::new();
    for (sig, form_id, subrecords) in records {
        if LVL_SIGS.contains(&sig.as_str()) && lvl_records.insert(*form_id, lvlo_form_ids(subrecords)).is_none() {
            order.push(*form_id);
        }
    }
    let mut visited = HashSet::new();
    for fid in order {
        if visited.contains(&fid) {
            continue;
        }
        if let Some(cycle) = walk_lvl(fid, &lvl_records, &mut Vec::new(), &mut visited) {
            let path = cycle.iter().map(|f| format!("0x{f:08X}")).collect::<Vec<_>>().join(" \u{2192} ");
            report.issues.push(Issue {
                severity: Severity::Error,
                category: IssueCategory::CircularList,
                plugin_handle: active.handle,
                plugin_name: active.plugin_name.clone(),
                message: format!("Circular leveled list: {path}"),
                form_id: Some(fid),
                path: None,
                signature: None,
            });
        }
    }
}

fn walk_lvl(
    fid: u32,
    lvl_records: &HashMap<u32, Vec<u32>>,
    stack: &mut Vec<u32>,
    visited: &mut HashSet<u32>,
) -> Option<Vec<u32>> {
    if let Some(at) = stack.iter().position(|&f| f == fid) {
        let mut cycle = stack[at..].to_vec();
        cycle.push(fid);
        return Some(cycle);
    }
    if visited.contains(&fid) {
        return None;
    }
    stack.push(fid);
    let mut found = None;
    for child in &lvl_records[&fid] {
        if lvl_records.contains_key(child)
            && let Some(cycle) = walk_lvl(*child, lvl_records, stack, visited)
        {
            found = Some(cycle);
            break;
        }
    }
    stack.pop();
    if found.is_none() {
        visited.insert(fid);
    }
    found
}

const SPEED_MULT_ACTOR_VALUE: u32 = 0x2DA;
const ACBS_TEMPLATE_FLAGS_OFFSET: usize = 14;
const TEMPLATE_USE_STATS: u16 = 0x2;

/// `TESNPC::InitItemImpl` compares SpeedMult against 1.0 unless the Stats template flag is set; an absent row reads 0.
fn npc_speed_mult_is_bad(subrecords: &[(String, Vec<u8>)]) -> bool {
    let stats_template = subrecords.iter().find(|(s, _)| s == "ACBS").is_some_and(|(_, acbs)| {
        acbs.get(ACBS_TEMPLATE_FLAGS_OFFSET..ACBS_TEMPLATE_FLAGS_OFFSET + 2)
            .is_some_and(|flags| u16::from_le_bytes([flags[0], flags[1]]) & TEMPLATE_USE_STATS != 0)
    });
    if stats_template {
        return false;
    }
    let speed = subrecords.iter().find(|(s, _)| s == "PRPS").and_then(|(_, rows)| {
        rows.chunks_exact(8).find(|row| u32::from_le_bytes(row[..4].try_into().unwrap()) & 0x00FF_FFFF == SPEED_MULT_ACTOR_VALUE)
            .map(|row| f32::from_le_bytes(row[4..8].try_into().unwrap()))
    });
    speed.unwrap_or(0.0) <= 1.0
}

/// The CK's "bad Speed Mult" and "cannot be scripted" / "contains scripted actors" load warnings.
fn check_npc_ck_warnings(active: &LoadedPlugin, report: &mut ValidationReport, records: &[RecordPayload]) {
    let list_members: HashSet<u32> =
        records.iter().filter(|(sig, _, _)| sig == "LVLN").flat_map(|(_, _, subrecords)| lvlo_form_ids(subrecords)).collect();
    for (sig, form_id, subrecords) in records.iter().filter(|(sig, _, _)| sig == "NPC_") {
        let label = record_label(sig, *form_id, subrecords);
        let mut warn = |subrecord: &str, message: String| {
            report.issues.push(Issue {
                severity: Severity::Warning,
                category: IssueCategory::CkCompatibility,
                plugin_handle: active.handle,
                plugin_name: active.plugin_name.clone(),
                message,
                form_id: Some(*form_id),
                path: Some(format!("NPC_.{subrecord}")),
                signature: Some(subrecord.to_owned()),
            });
        };
        if npc_speed_mult_is_bad(subrecords) {
            warn("PRPS", format!("CK compatibility: {label} has SpeedMult <= 1 or no SpeedMult row without the Stats template flag"));
        }
        if list_members.contains(form_id) && subrecords.iter().any(|(s, _)| s == "VMAD") {
            warn("VMAD", format!("CK compatibility: {label} has a script but is a leveled list member; a leveled actor binds its wrapper's script, not this one"));
        }
    }
}

fn check_leveled_entry_order(active: &LoadedPlugin, report: &mut ValidationReport, records: &[RecordPayload]) {
    for (sig, form_id, subrecords) in records {
        if !LVL_SIGS.contains(&sig.as_str()) {
            continue;
        }
        let Some((severity, problem)) = leveled_entry_problem(subrecords) else { continue };
        report.issues.push(Issue {
            severity,
            category: IssueCategory::CkCompatibility,
            plugin_handle: active.handle,
            plugin_name: active.plugin_name.clone(),
            message: format!("CK compatibility: {sig} 0x{form_id:08X} {problem}"),
            form_id: Some(*form_id),
            path: Some(format!("{sig}.LVLO")),
            signature: Some("LVLO".to_owned()),
        });
    }
}

/// `TESLeveledList::AddLeveledObject` keeps the base-list count in a u8 and inserts an entry below an already placed
/// level by growing the LLCT-sized array, which strands a null slot the CK reports as Leveled Object Form (00000000).
fn leveled_entry_problem(subrecords: &[(String, Vec<u8>)]) -> Option<(Severity, String)> {
    let levels: Vec<u16> = subrecords
        .iter()
        .filter(|(sig, _)| sig == "LVLO")
        .flat_map(|(_, data)| data.chunks_exact(LVLO_STRIDE).map(|row| u16::from_le_bytes([row[0], row[1]])))
        .collect();
    if levels.len() > u8::MAX as usize {
        return Some((Severity::Error, format!("has {} LVLO entries; the engine's u8 count wraps and discards entries", levels.len())));
    }
    let preallocated = subrecords.iter().any(|(sig, _)| sig == "LLCT");
    (preallocated && !levels.is_sorted()).then(|| (Severity::Warning, "has LVLO entries out of ascending level order".to_owned()))
}

fn lvlo_form_ids(subrecords: &[(String, Vec<u8>)]) -> Vec<u32> {
    subrecords
        .iter()
        .filter(|(sig, _)| sig == "LVLO")
        .flat_map(|(_, data)| {
            data.chunks_exact(LVLO_STRIDE).map(|row| {
                u32::from_le_bytes(row[LVLO_FORMID_OFFSET..LVLO_FORMID_OFFSET + 4].try_into().unwrap())
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::session::SessionOptions;
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};

    #[test]
    fn leveled_entries_must_ascend_when_preallocated_and_fit_a_u8() {
        let row = |level: u16| {
            let mut data = vec![0u8; LVLO_STRIDE];
            data[..2].copy_from_slice(&level.to_le_bytes());
            ("LVLO".to_owned(), data)
        };
        let llct = ("LLCT".to_owned(), vec![2]);
        assert!(leveled_entry_problem(&[llct.clone(), row(1), row(5)]).is_none());
        assert!(leveled_entry_problem(&[row(5), row(1)]).is_none());
        assert!(matches!(leveled_entry_problem(&[llct, row(5), row(1)]), Some((Severity::Warning, _))));
        let overlong: Vec<_> = (0..256).map(|_| row(1)).collect();
        assert!(matches!(leveled_entry_problem(&overlong), Some((Severity::Error, _))));
    }

    fn issues_json(session: &EditorSession, report: &ValidationReport) -> Value {
        Value::Array(
            report
                .issues
                .iter()
                .map(|i| {
                    let plugin = session.get_by_handle(i.plugin_handle).map(|p| p.plugin_name.clone());
                    json!({"severity": i.severity.as_str(), "category": i.category.as_str(),
                        "plugin_name": i.plugin_name, "plugin": plugin, "message": i.message,
                        "form_id": i.form_id, "path": i.path, "signature": i.signature})
                })
                .collect(),
        )
    }

    /// The goldens were captured with the arrow mojibake'd (UTF-8 bytes read as cp1252); the real
    /// arrow is what is emitted.
    fn demojibake(v: &mut Value) {
        match v {
            Value::String(s) => *s = s.replace("\u{e2}\u{2020}\u{2019}", "\u{2192}"),
            Value::Array(a) => a.iter_mut().for_each(demojibake),
            Value::Object(o) => o.values_mut().for_each(demojibake),
            _ => {}
        }
    }

    fn session(dir: &Path, lazy: bool) -> EditorSession {
        EditorSession::new(SessionOptions {
            auto_scan_conflicts: false,
            master_search_paths: vec![dir.to_path_buf()],
            lazy_masters: lazy,
            ..SessionOptions::default()
        })
    }

    fn handle_of(s: &EditorSession, name: &str) -> u64 {
        s.get_by_name(name).unwrap_or_else(|| panic!("{name} not loaded")).handle
    }

    fn replay(case: &str) -> (usize, usize) {
        let Some(root) = std::env::var_os("MK_PARITY_DIR") else {
            eprintln!("MK_PARITY_DIR unset; skipping");
            return (0, 0);
        };
        let g3 = PathBuf::from(root).join("c13/g3");
        let golden: Value =
            serde_json::from_str(&source_vfs::read_to_string(g3.join("session").join(format!("{case}.json"))).unwrap())
                .unwrap();
        let fixtures = g3.join("fixtures");
        let (mut eager, mut lazy, empty) =
            (session(&fixtures, false), session(&fixtures, true), session(&fixtures, false));
        let (mut passed, mut total) = (0, 0);
        for step in golden["steps"].as_array().unwrap() {
            let op = step["op"].as_str().unwrap();
            let args = &step["args"];
            let (sess, report) = match op {
                "load" | "load_eager" => {
                    eager.load(&fixtures.join(args["path"].as_str().unwrap()), None, None).unwrap();
                    continue;
                }
                "load_lazy" => {
                    lazy.load(&fixtures.join(args["path"].as_str().unwrap()), Some("fo4"), None).unwrap();
                    continue;
                }
                "validate_by_handle" => {
                    let h = handle_of(&eager, args["handle"].as_str().unwrap());
                    (&eager, validate(&eager, Some(h)))
                }
                "validate_default_active" | "validate" => (&eager, validate(&eager, None)),
                "validate_unknown_handle" => (&eager, validate(&eager, Some(args["handle"].as_u64().unwrap()))),
                "validate_empty_session" => (&empty, validate(&empty, None)),
                "validate_eager" => (&eager, validate(&eager, Some(handle_of(&eager, "Bad.esp")))),
                "validate_lazy" => (&lazy, validate(&lazy, Some(handle_of(&lazy, "Bad.esp")))),
                _ => continue,
            };
            total += 1;
            let mut actual = issues_json(sess, &report.unwrap());
            let mut expected = step["return_value"].clone();
            demojibake(&mut actual);
            demojibake(&mut expected);
            if actual == expected {
                passed += 1;
            } else {
                eprintln!("{case}/{op} mismatch:\n{actual:#}\nexpected:\n{expected:#}");
            }
        }
        (passed, total)
    }

    #[test]
    fn replays_validate_goldens() {
        for case in ["validate", "validate_lazy_masters", "load_missing_master"] {
            let (passed, total) = replay(case);
            eprintln!("{case}: {passed}/{total}");
            assert_eq!(passed, total, "{case}");
        }
    }

    #[test]
    fn detects_lvl_cycle() {
        let records: HashMap<u32, Vec<u32>> = HashMap::from([(1, vec![2]), (2, vec![1]), (3, vec![1])]);
        let cycle = walk_lvl(3, &records, &mut Vec::new(), &mut HashSet::new());
        assert_eq!(cycle, Some(vec![1, 2, 1]));
    }

    fn sub(sig: &str, data: &[u8]) -> Vec<u8> {
        let mut out = sig.as_bytes().to_vec();
        out.extend((data.len() as u16).to_le_bytes());
        out.extend(data);
        out
    }

    fn record_bytes(sig: &str, flags: u32, form_id: u32, subs: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = subs.concat();
        let mut out = sig.as_bytes().to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(flags.to_le_bytes());
        out.extend(form_id.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(131u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(body);
        out
    }

    fn group_bytes(sig: &str, records: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = records.concat();
        let mut out = b"GRUP".to_vec();
        out.extend((body.len() as u32 + 24).to_le_bytes());
        out.extend(sig.as_bytes());
        out.extend([0u8; 12]);
        out.extend(body);
        out
    }

    /// A FO4 plugin: TES4 header (flags, masters) then one top group per `(sig, records)`.
    fn plugin_bytes(header_flags: u32, masters: &[&str], groups: &[(&str, Vec<Vec<u8>>)]) -> Vec<u8> {
        let mut header = vec![sub("HEDR", &[&1.0f32.to_le_bytes()[..], &[0u8; 8]].concat())];
        for master in masters {
            header.push(sub("MAST", &[master.as_bytes(), &[0]].concat()));
            header.push(sub("DATA", &[0u8; 8]));
        }
        let mut out = record_bytes("TES4", header_flags, 0, &header);
        for (sig, records) in groups {
            out.extend(group_bytes(sig, records));
        }
        out
    }

    fn fid(raw: u32) -> [u8; 4] {
        raw.to_le_bytes()
    }

    /// `struct:B,B,B,B,I,H,B,B,I,I,I,I,i` with Run On = Reference.
    fn ctda(function: u16, parameter_1: u32, reference: u32) -> Vec<u8> {
        let mut data = vec![0u8; 4];
        data.extend(0f32.to_le_bytes());
        data.extend(function.to_le_bytes());
        data.extend([0, 0]);
        data.extend(fid(parameter_1));
        data.extend(0u32.to_le_bytes());
        data.extend(2u32.to_le_bytes());
        data.extend(fid(reference));
        data.extend((-1i32).to_le_bytes());
        sub("CTDA", &data)
    }

    /// VMAD with one script holding one Object property (object format 2).
    fn vmad(property_flags: u8, object: u32) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend(6i16.to_le_bytes());
        data.extend(2i16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(b'S');
        data.push(0);
        data.extend(1u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(b'p');
        data.push(1);
        data.push(property_flags);
        // Object v2: unused, alias -1 (none).
        data.extend([0, 0, 0xFF, 0xFF]);
        data.extend(fid(object));
        sub("VMAD", &data)
    }

    /// Two merged meshes (0xA, 0xB) with one reference each.
    const MERGED_LIST: [u32; 8] = [2, 4, 0xA, 0xB, 0x0801, 0xA, 0x0802, 0xB];

    fn merged_list(words: [u32; 8]) -> Vec<u8> {
        sub("XCRI", &words.map(u32::to_le_bytes).concat())
    }

    fn check_errors(name: &str, esp: Vec<u8>) -> Vec<String> {
        issues_of(name, esp, Severity::Error)
    }

    fn issues_of(name: &str, esp: Vec<u8>, severity: Severity) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("mk_check_errors_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Base.esm: a package, a persistent and a non-persistent reference, a static, a cell with a merged object list.
        let base = plugin_bytes(
            0x1,
            &[],
            &[
                ("PACK", vec![record_bytes("PACK", 0, 0x0800, &[sub("EDID", b"Pkg\0")])]),
                ("STAT", vec![record_bytes("STAT", 0, 0x0803, &[sub("EDID", b"Static\0")])]),
                ("REFR", vec![
                    record_bytes("REFR", 0x400, 0x0801, &[sub("NAME", &fid(0x0803))]),
                    record_bytes("REFR", 0, 0x0802, &[sub("NAME", &fid(0x0803))]),
                ]),
                ("CELL", vec![record_bytes("CELL", 0, 0x0804, &[merged_list(MERGED_LIST)])]),
            ],
        );
        std::fs::write(dir.join("Base.esm"), base).unwrap();
        let path = dir.join(format!("{name}.esp"));
        std::fs::write(&path, esp).unwrap();
        let mut session = session(&dir, true);
        let handle = session.load(&path, Some("fo4"), None).unwrap().handle;
        let report = validate(&session, Some(handle)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        report
            .issues
            .iter()
            .filter(|i| i.severity == severity)
            .map(|i| i.message.clone())
            .collect()
    }

    #[test]
    fn check_errors_warns_on_scripted_list_members_and_missing_speed_mult() {
        let mut lvlo = vec![1, 0, 0, 0];
        lvlo.extend(fid(0x0810));
        lvlo.extend([1, 0, 0, 0]);
        let mut speed = fid(0x0002DA).to_vec();
        speed.extend(100f32.to_le_bytes());
        let scripted = record_bytes("NPC_", 0, 0x0810, &[sub("EDID", b"Listed\0"), vmad(0, 0x0803), sub("PRPS", &speed)]);
        let no_speed = record_bytes("NPC_", 0, 0x0811, &[sub("EDID", b"NoSpeed\0")]);
        let list = record_bytes("LVLN", 0, 0x0812, &[sub("EDID", b"List\0"), sub("LVLO", &lvlo)]);
        let esp = plugin_bytes(0, &["Base.esm"], &[("NPC_", vec![scripted, no_speed]), ("LVLN", vec![list])]);
        let warnings = issues_of("npc_ck_warnings", esp, Severity::Warning);
        let about = |needle: &str| warnings.iter().filter(|m| m.contains(needle)).count();
        assert_eq!(about("leveled list member"), 1, "{warnings:?}");
        assert_eq!(about("SpeedMult"), 1, "{warnings:?}");
    }

    #[test]
    fn check_errors_quest_after_its_topic_room_counts_and_xpwr_size() {
        let refr = |id, subs: &[Vec<u8>]| record_bytes("REFR", 0, id, subs);
        let esp = plugin_bytes(0, &["Base.esm"], &[
            ("DIAL", vec![record_bytes("DIAL", 0, 0x0100_0910, &[sub("QNAM", &fid(0x0100_0911))])]),
            ("QUST", vec![record_bytes("QUST", 0, 0x0100_0911, &[sub("EDID", b"Q\0")])]),
            ("REFR", vec![
                refr(0x0100_0912, &[sub("NAME", &fid(0x0803)), sub("XRMR", &[2, 0, 1, 0]), sub("XLRM", &fid(0x0100_0913))]),
                refr(0x0100_0914, &[sub("NAME", &fid(0x0803)), sub("XPWR", &[0; 8])]),
            ]),
        ]);
        let errors = check_errors("order_rooms_xpwr", esp);
        let has = |needle: &str| errors.iter().any(|e| e.contains(needle));
        assert!(has("is not loaded before the topic") && has("XRMR counts 2 linked rooms but has 1 XLRM") && has("XPWR is 8 bytes"), "{errors:#?}");
    }

    #[test]
    fn world_persistent_cell_with_a_location_warns_but_a_grid_cell_does_not() {
        let nested = |group_type: u32, label: u32, body: Vec<u8>| {
            let mut out = b"GRUP".to_vec();
            out.extend((body.len() as u32 + 24).to_le_bytes());
            out.extend(label.to_le_bytes());
            out.extend(group_type.to_le_bytes());
            out.extend([0u8; 8]);
            out.extend(body);
            out
        };
        let cell = |id| record_bytes("CELL", 0, id, &[sub("XLCN", &fid(0x0803))]);
        let block = nested(4, 0, cell(0x0100_0922));
        let children = nested(1, 0x0100_0920, [cell(0x0100_0921), block].concat());
        let esp = plugin_bytes(0, &["Base.esm"], &[("WRLD", vec![record_bytes("WRLD", 0, 0x0100_0920, &[]), children])]);
        let warnings = issues_of("persistent_cell_xlcn", esp, Severity::Warning);
        let flagged = |id: &str| warnings.iter().any(|w| w.contains(id) && w.contains("world persistent cell"));
        assert!(flagged("0x01000921") && !flagged("0x01000922"), "{warnings:#?}");
    }

    #[test]
    fn a_copied_merged_object_list_warns_but_a_rebuilt_one_or_dates_alone_do_not() {
        // The Creation Kit writes the pairs of an unchanged list in another order.
        let saved_again = merged_list([2, 4, 0xA, 0xB, 0x0802, 0xB, 0x0801, 0xA]);
        let rebuilt = merged_list([2, 4, 0xB, 0xA, 0x0801, 0xA, 0x0802, 0xB]);
        for (name, flags, subs, expected) in [
            ("list_copied", 0, vec![merged_list(MERGED_LIST)], 1),
            ("list_copied_esm", 0x1, vec![merged_list(MERGED_LIST)], 1),
            ("list_saved_again", 0, vec![saved_again], 1),
            ("list_rebuilt", 0, vec![rebuilt], 0),
            ("list_dates", 0, vec![sub("VISI", &[1, 0]), sub("PCMB", &[1, 0])], 0),
        ] {
            let esp = plugin_bytes(flags, &["Base.esm"], &[("CELL", vec![record_bytes("CELL", 0, 0x0804, &subs)])]);
            let warnings = issues_of(name, esp, Severity::Warning);
            assert_eq!(warnings.iter().filter(|w| w.contains("merged object list")).count(), expected, "{name}: {warnings:#?}");
        }
    }

    #[test]
    fn duplicate_editor_ids_are_errors_case_insensitively() {
        let esp = plugin_bytes(0, &["Base.esm"], &[
            ("KYWD", vec![record_bytes("KYWD", 0, 0x0100_0920, &[sub("EDID", b"Same\0")])]),
            ("STAT", vec![record_bytes("STAT", 0, 0x0100_0921, &[sub("EDID", b"SAME\0")])]),
        ]);
        let errors = check_errors("dup_edid", esp);
        assert!(errors.iter().any(|w| w.contains("repeats EditorID SAME of 0x01000920")), "{errors:#?}");
    }

    #[test]
    fn make_editor_ids_unique_keeps_the_lowest_form_id_and_is_order_independent() {
        let renames = |name: &str, esp: Vec<u8>| {
            let dir = std::env::temp_dir().join(format!("mk_unique_edid_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{name}.esp"));
            std::fs::write(&path, esp).unwrap();
            let mut session = session(&dir, true);
            let handle = session.load(&path, Some("fo4"), None).unwrap().handle;
            let renamed = rt::plugin_handle_make_editor_ids_unique_native(handle).unwrap();
            let left = rt::plugin_handle_duplicate_editor_ids_native(handle).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(left.is_empty(), "{left:#?}");
            renamed
        };
        let same = |id| record_bytes("STAT", 0, id, &[sub("EDID", b"Same\0")]);
        let taken = record_bytes("STAT", 0, 0x0100_0900, &[sub("EDID", b"same_000922\0")]);
        let forward = renames("forward", plugin_bytes(0, &[], &[("STAT", vec![same(0x0100_0921), same(0x0100_0922), taken.clone()])]));
        let backward = renames("backward", plugin_bytes(0, &[], &[("STAT", vec![taken, same(0x0100_0922), same(0x0100_0921)])]));
        assert_eq!(forward, vec![(0x0100_0922, "Same".to_owned(), "Same_000922X".to_owned())]);
        assert_eq!(forward, backward);
    }

    #[test]
    fn check_errors_duplicate_id_resolves_to_its_first_record() {
        let ynam = |target: u32| record_bytes("MISC", 0, 0x0100_0902, &[sub("EDID", b"M\0"), sub("YNAM", &fid(target))]);
        let sndr = || record_bytes("SNDR", 0, 0x0100_0900, &[sub("EDID", b"S\0")]);
        let stat = || record_bytes("STAT", 0, 0x0100_0900, &[sub("EDID", b"T\0")]);
        let wrong = "MISC \\ YNAM - Sound - Pick Up -> Found a STAT reference, expected: SNDR".to_string();

        let wrong_type_first = plugin_bytes(0, &["Base.esm"], &[("STAT", vec![stat()]), ("SNDR", vec![sndr()]), ("MISC", vec![ynam(0x0100_0900)])]);
        assert!(check_errors("dup_stat_first", wrong_type_first).contains(&wrong));

        let right_type_first = plugin_bytes(0, &["Base.esm"], &[("SNDR", vec![sndr()]), ("STAT", vec![stat()]), ("MISC", vec![ynam(0x0100_0900)])]);
        assert!(!check_errors("dup_sndr_first", right_type_first).contains(&wrong));
    }

    #[test]
    fn check_errors_linked_alias_must_exist_in_the_quest() {
        let alla = [fid(0), 7i32.to_le_bytes()].concat();
        let esp = plugin_bytes(0, &["Base.esm"], &[(
            "QUST",
            vec![record_bytes("QUST", 0, 0x0100_0900, &[sub("EDID", b"Q\0"), sub("ALST", &7u32.to_le_bytes()), sub("ALLA", &[&alla[..], &fid(0), &9i32.to_le_bytes()].concat())])],
        )]);
        let errors = check_errors("alla", esp);
        assert!(
            errors.contains(&"QUST \\ ALLA - Linked Aliases \\ Linked Alias #1 \\ Alias -> <Warning: Quest Alias [9] not found in \"Q [QUST:01000900]\">".to_string()),
            "{errors:#?}"
        );
        assert!(!errors.iter().any(|e| e.contains("Linked Alias #0 \\ Alias")), "{errors:#?}");
    }

    #[test]
    fn check_errors_condition_parameters_follow_the_function() {
        // GetIsID (72) takes a base object; 0x0100ABCD resolves nowhere. Run On = Reference
        // makes the Reference union arm a FormID, which resolves into the master.
        let esp = plugin_bytes(0, &["Base.esm"], &[(
            "PACK",
            vec![record_bytes("PACK", 0, 0x0100_0900, &[sub("EDID", b"P\0"), ctda(72, 0x0100_ABCD, 0x0000_0801)])],
        )]);
        let errors = check_errors("ctda", esp);
        assert!(
            errors.contains(&"PACK \\ CTDA \\ Parameter #1 -> [0100ABCD] <Error: Could not be resolved>".to_string()),
            "{errors:#?}"
        );
        assert!(!errors.iter().any(|e| e.contains("\\ Reference ->")), "{errors:#?}");
    }

    #[test]
    fn check_errors_get_event_data_parameter_follows_the_event_function() {
        // GetEventData (576): Parameter #1 = event member << 16 | event function.
        let event_data = |event: u32, data: u32| {
            let mut c = ctda(576, event, 0);
            c[6 + 16..6 + 20].copy_from_slice(&fid(data));
            c
        };
        let keyword = 0x0100_0901;
        let esp = plugin_bytes(0, &["Base.esm"], &[
            ("KYWD", vec![record_bytes("KYWD", 0, keyword, &[sub("EDID", b"K\0")])]),
            ("PACK", vec![record_bytes("PACK", 0, 0x0100_0900, &[
                sub("EDID", b"P\0"),
                event_data(0x3156_0002, 0),       // GetValue, V1: unused
                event_data(0x3156_0004, 0),       // GetItemValue: unused
                event_data(0x314B_0000, keyword), // GetIsID, K1
                event_data(0x314B_0003, 0),       // HasKeyword, K1
                event_data(0x314B_0001, keyword), // IsInList, K1
            ])]),
        ]);
        let errors = check_errors("get_event_data", esp);
        let parameter_2: Vec<&String> = errors.iter().filter(|e| e.contains("Parameter #2")).collect();
        assert_eq!(
            parameter_2,
            [
                "PACK \\ CTDA \\ Parameter #2 -> Found a NULL reference, expected: KYWD",
                "PACK \\ CTDA \\ Parameter #2 -> Found a KYWD reference, expected: FLST",
            ],
            "{errors:#?}"
        );
    }

    #[test]
    fn check_errors_persistent_targets_and_linked_refs() {
        let xtel = [&fid(0x0000_0802)[..], &[0u8; 24], &[0u8; 8]].concat();
        let xlkr = [fid(0), fid(0x0100_0ABC)].concat();
        let esp = plugin_bytes(0, &["Base.esm"], &[(
            "REFR",
            vec![
                record_bytes("REFR", 0, 0x0100_0901, &[sub("NAME", &fid(0x0803)), sub("XTEL", &xtel), sub("XLKR", &xlkr)]),
                // The same door through the persistent reference is fine.
                record_bytes("REFR", 0, 0x0100_0902, &[sub("NAME", &fid(0x0803)), sub("XTEL", &[&fid(0x0000_0801)[..], &[0u8; 32]].concat())]),
            ],
        )]);
        let errors = check_errors("refr", esp);
        assert_eq!(errors.iter().filter(|e| e.ends_with("Target is not persistent")).count(), 1, "{errors:#?}");
        assert!(errors.contains(&"REFR \\ XTEL - Teleport Destination \\ Door -> Target is not persistent".to_string()));
        assert!(
            errors.contains(&"REFR \\ XLKR - Linked Reference \\ Ref -> [01000ABC] <Error: Could not be resolved>".to_string()),
            "{errors:#?}"
        );
    }

    #[test]
    fn check_errors_vmad_property_flags_and_objects() {
        let esp = plugin_bytes(0, &["Base.esm"], &[(
            "ACTI",
            vec![
                record_bytes("ACTI", 0, 0x0100_0903, &[sub("EDID", b"A\0"), vmad(0, 0x0100_0DEF)]),
                // Edited (1) is a named flag value and the object resolves.
                record_bytes("ACTI", 0, 0x0100_0904, &[sub("EDID", b"B\0"), vmad(1, 0x0000_0803)]),
            ],
        )]);
        let errors = check_errors("vmad", esp);
        let prefix = "ACTI \\ VMAD - Virtual Machine Adapter \\ Scripts \\ Script \\ Properties \\ Property";
        assert!(errors.contains(&format!("{prefix} \\ Flags -> <Unknown: 0>")), "{errors:#?}");
        assert!(
            errors.contains(&format!(
                "{prefix} \\ Value \\ Object Union \\ Object v2 \\ FormID -> [01000DEF] <Error: Could not be resolved>"
            )),
            "{errors:#?}"
        );
        assert_eq!(errors.iter().filter(|e| e.starts_with("ACTI \\ VMAD")).count(), 2, "{errors:#?}");
    }

    #[test]
    fn check_errors_null_short_and_deleted() {
        let esp = plugin_bytes(0, &["Base.esm"], &[
            // KYWD.DATA (Attraction Rule) does not allow NULL.
            ("KYWD", vec![record_bytes("KYWD", 0, 0x0100_0905, &[sub("EDID", b"K\0"), sub("DATA", &fid(0))])]),
            // A deleted record that still carries data.
            ("STAT", vec![record_bytes("STAT", 0x20, 0x0100_0906, &[sub("EDID", b"Gone\0")])]),
        ]);
        let errors = check_errors("null", esp);
        assert!(
            errors.contains(&"KYWD \\ DATA - Attraction Rule -> Found a NULL reference, expected: AORU".to_string()),
            "{errors:#?}"
        );
        assert!(
            errors.contains(&"STAT -> Record marked as deleted, but contains: Editor ID".to_string()),
            "{errors:#?}"
        );
    }

    #[test]
    fn check_errors_missing_required_and_package_quest_overlay() {
        let esp = plugin_bytes(0, &["Base.esm"], &[
            ("NPC_", vec![record_bytes("NPC_", 0, 0x0100_0907, &[sub("EDID", b"NoClass\0")])]),
            // A package without QNAM has no quest to stand in for GetStage's NULL quest.
            ("PACK", vec![record_bytes("PACK", 0, 0x0100_0908, &[sub("EDID", b"P\0"), ctda(58, 0, 0)])]),
        ]);
        let errors = check_errors("required", esp);
        assert!(
            errors.contains(&"NPC_ \\ CNAM - Class -> Found a NULL reference, expected: CLAS".to_string()),
            "{errors:#?}"
        );
        assert!(
            errors.iter().any(|e| e.starts_with("PACK \\ CTDA") && e.ends_with("Found a NULL reference, expected: QUST")),
            "{errors:#?}"
        );
    }

    #[test]
    fn check_errors_missing_set_required_and_required_scope() {
        let esp = plugin_bytes(0, &["Base.esm"], &[
            // RNAM is `.SetRequired` (not the positional aRequired); a NPC_ without it is NULL.
            ("NPC_", vec![record_bytes("NPC_", 0, 0x0100_0907, &[sub("EDID", b"NoRace\0")])]),
            // SCOL Parts is a required array: xEdit instantiates one Part with a NULL Static.
            ("SCOL", vec![record_bytes("SCOL", 0, 0x0100_0909, &[sub("EDID", b"NoParts\0")])]),
        ]);
        let errors = check_errors("set_required", esp);
        assert!(errors.contains(&"NPC_ \\ RNAM - Race -> Found a NULL reference, expected: RACE".to_string()), "{errors:#?}");
        assert!(
            errors.contains(
                &"SCOL \\ Parts \\ Part \\ ONAM - Static -> Found a NULL reference, expected: ACTI,ALCH,AMMO,BOOK,CONT,DOOR,FLOR,FURN,MISC,MSTT,STAT,TERM,WEAP"
                    .to_string()
            ),
            "{errors:#?}"
        );
    }
}
