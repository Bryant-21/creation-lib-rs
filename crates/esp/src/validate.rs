//! Native error checker for the editor session: validates one plugin handle against the rest of the load order.
//! Categories: missing_master, broken_reference, parse_error, itm, udr.
//!
//! Record walking, form-id resolution and master-byte equality checks run against lazy per-handle index sections.

use crate::error::{EspError, EspResult};
use std::collections::HashMap;
use std::sync::Arc;

use crate::plugin_runtime::{
    ParsedItem, ParsedPlugin, ParsedRecord, ParsedSubrecord, RefTargetSpec, RefsSection,
    build_refs_section, compiled_schema_for_game, ensure_core_section, ensure_records_section,
    first_defined_records, form_key_refs, is_known_formid_array_subrecord, is_known_formid_subrecord,
    lazy_materialize_record, plugin_handle_store_ref, resolve_form_id_to_form_key, CompiledSchema,
    SchemaSubrecordJson,
};
use crate::plugin_runtime::strings::load_string_tables;
use crate::validate_links::LinkedRecords;
use crate::validate_refs::{FormIdSite, SiteLabel, codec_width, labelled_elements, lstring_id, subrecord_formid_sites};

const RECORD_FLAG_DELETED: u32 = 0x0000_0020;
const HEADER_FLAG_MASTER: u32 = 0x0000_0001;
const HEADER_FLAG_LOCALIZED: u32 = 0x0000_0080;
const LOCAL_FORM_INDEX: u8 = 0xFF;

struct PluginMeta {
    name: String,
    own_index: u8,
    masters: Vec<String>,
    /// Lowercased master plugin names in load order.
    masters_lower: Vec<String>,
    is_master: bool,
}

struct Issue {
    severity: &'static str,
    category: &'static str,
    plugin_handle: u64,
    plugin_name: String,
    message: String,
    form_id: Option<u32>,
    path: Option<String>,
    signature: Option<String>,
}

type IssuePayload = (
    String,
    String,
    u64,
    String,
    String,
    Option<u32>,
    Option<String>,
    Option<String>,
);

/// The schema spec each subrecord binds to: the occurrence the order walk matched
/// it to, else the first spec sharing its signature. `None` for the whole record
/// when its type is not in the schema; `None` per subrecord for unknown signatures.
fn bound_subrecord_specs<'s>(
    record: &ParsedRecord,
    schema: Option<&'s CompiledSchema>,
) -> Option<Vec<Option<&'s SchemaSubrecordJson>>> {
    let specs = &schema?.records.get(record.signature.as_str())?.subrecords;
    let record_spec = schema?.records.get(record.signature.as_str())?;
    let (_, bound) =
        crate::validate_walker::record_subrecord_order_walk(record, record_spec.allow_unordered, specs);
    Some(
        record
            .subrecords
            .iter()
            .zip(bound)
            .map(|(sub, pos)| crate::validate_walker::bound_or_fitting_spec(specs, pos, sub))
            .collect(),
    )
}

#[derive(PartialEq)]
enum RefShape {
    Single,
    Array,
    None,
}

/// Whether a subrecord holds a FormID. A schema-known subrecord answers from its
/// codec (DIAL.PNAM is a float, DIAL.SNAM a 4-char subtype); only subrecords the
/// schema doesn't describe fall back to the signature heuristic.
fn ref_shape(sub: &ParsedSubrecord, spec: Option<&SchemaSubrecordJson>, schema_known: bool) -> RefShape {
    let len = sub.data.len();
    if schema_known {
        return match spec.and_then(|s| s.codec.as_deref()) {
            Some("formid") if len >= 4 => RefShape::Single,
            Some("formid_array") if len > 0 && len % 4 == 0 => RefShape::Array,
            _ => RefShape::None,
        };
    }
    let sig = sub.signature.as_str();
    match sub.semantic_type.as_deref() {
        Some("formid") if len >= 4 => return RefShape::Single,
        Some("formid_array") if len > 0 && len % 4 == 0 => return RefShape::Array,
        _ => {}
    }
    if len == 4 && is_known_formid_subrecord(sig) {
        RefShape::Single
    } else if len > 0 && len % 4 == 0 && is_known_formid_array_subrecord(sig) {
        RefShape::Array
    } else {
        RefShape::None
    }
}

const RECORD_FLAG_PERSISTENT: u32 = 0x0000_0400;
const PLAYER_REF: u32 = 0x0000_0014;

/// What a FormID resolves to: the target's signature and the record flags of its
/// winning override (the active plugin's override when it has one).
struct Target<'a> {
    signature: &'a str,
    flags: u32,
}

/// Every record of each loaded plugin keyed by `(handle, object id)`, plus the active
/// plugin's overrides of master records keyed by their raw FormID.
struct TargetIndex {
    defined: HashMap<u64, HashMap<u32, (smol_str::SmolStr, u32)>>,
    active_overrides: HashMap<u32, u32>,
}

impl TargetIndex {
    /// Route a raw FormID through the active plugin's master list the way xEdit's
    /// `RecordByFormID` does. None: it does not resolve.
    fn resolve(
        &self,
        raw_fid: u32,
        active_meta: &PluginMeta,
        metas: &HashMap<u64, PluginMeta>,
        name_to_handle: &HashMap<String, u64>,
        active_handle: u64,
    ) -> Option<Target<'_>> {
        let object_id = raw_fid & 0x00FF_FFFF;
        let high = (raw_fid >> 24) as u8;
        let owner = if high == LOCAL_FORM_INDEX || high == active_meta.own_index {
            active_handle
        } else {
            let master_name = active_meta.masters_lower.get(high as usize)?;
            let owner = *name_to_handle.get(master_name)?;
            metas.get(&owner)?;
            owner
        };
        let (signature, flags) = self.defined.get(&owner)?.get(&object_id)?;
        let flags = self.active_overrides.get(&raw_fid).copied().unwrap_or(*flags);
        Some(Target { signature, flags })
    }
}

/// xEdit `TwbFormIDChecked.Check` / `TwbFormIDDefFormater.Check` for one FormID value.
/// Returns `(category, message)` for a finding.
fn check_formid<'t>(
    raw: u32,
    targets: Option<&RefTargetSpec<'_>>,
    arms: &[RefTargetSpec<'_>],
    persistent: bool,
    resolve: impl FnOnce(u32) -> Option<Target<'t>>,
) -> Option<(&'static str, String)> {
    let allows = |sig: &str| {
        targets.is_none_or(|t| t.allows_target(sig)) || arms.iter().any(|arm| arm.allows_target(sig))
    };
    let declares = |sig: &str| {
        targets.is_some_and(|t| t.targets.iter().any(|s| s == sig))
            || arms.iter().any(|arm| arm.targets.iter().any(|s| s == sig))
    };
    let mismatch = |found: &str| {
        let expected = targets.map(RefTargetSpec::expected_label).unwrap_or_default();
        Some(("field_error", format!("Found a {found} reference, expected: {expected}")))
    };
    if raw == 0 {
        // TRGT stands in for NULL in a list that names TRGT but not NULL.
        if targets.is_some() && !allows("NULL") && !declares("TRGT") {
            return mismatch("NULL");
        }
        return None;
    }
    if raw == u32::MAX {
        if targets.is_some() && !declares("FFFF") {
            let expected = targets.map(RefTargetSpec::expected_label).unwrap_or_default();
            return Some(("field_error", format!("Found a None (FFFFFFFF) reference, expected: {expected}")));
        }
        return None;
    }
    if raw == PLAYER_REF {
        if targets.is_some() && !allows("PLYR") {
            return mismatch("PLYR");
        }
        return None;
    }
    match resolve(raw) {
        Some(Target { signature, .. }) if targets.is_some() && !allows(signature) => mismatch(signature),
        Some(Target { flags, .. }) if persistent && flags & RECORD_FLAG_PERSISTENT == 0 => {
            Some(("field_error", "Target is not persistent".to_string()))
        }
        Some(_) => None,
        // xEdit leaves the hardcoded range (< $800) alone.
        None if raw >= 0x800 => Some((
            "broken_reference",
            format!("[{raw:08X}] <Error: Could not be resolved>"),
        )),
        None => None,
    }
}

/// xEdit's element path below the record: `SUB - Label \ Field #i`.
fn site_path(sub: &ParsedSubrecord, spec: Option<&SchemaSubrecordJson>, label: &SiteLabel<'_>) -> String {
    let sub_sig = sub.signature.as_str();
    let head = match spec.and_then(|s| s.display_label.as_deref()) {
        Some(display) => format!("{sub_sig} - {display}"),
        None => sub_sig.to_string(),
    };
    match label {
        SiteLabel::Whole => head,
        SiteLabel::Field(field) => format!("{head} \\ {field}"),
        SiteLabel::Element(field, index) => format!("{head} \\ {field} #{index}"),
        SiteLabel::Path(path) => path.clone(),
    }
}

/// FormID sites of a subrecord the schema does not describe: the signature heuristic,
/// resolution only.
fn heuristic_sites(sub: &ParsedSubrecord, sites: &mut Vec<FormIdSite<'_>>) {
    match ref_shape(sub, None, false) {
        RefShape::Single => sites.push(FormIdSite {
            label: SiteLabel::Whole,
            raw: read_le_u32(&sub.data),
            targets: None,
            persistent: false,
        }),
        RefShape::Array => sites.extend(sub.data.chunks_exact(4).enumerate().map(|(i, c)| FormIdSite {
            label: SiteLabel::Element("", i),
            raw: u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
            targets: None,
            persistent: false,
        })),
        RefShape::None => {}
    }
}

fn read_le_u32(data: &[u8]) -> u32 {
    u32::from_le_bytes([data[0], data[1], data[2], data[3]])
}

fn count_inbound_refs(
    target_form_key: &str,
    refs_by_handle: &HashMap<u64, Arc<RefsSection>>,
) -> usize {
    let mut total = 0usize;
    for refs_section in refs_by_handle.values() {
        if let Some(refs) = form_key_refs(&refs_section.reverse_refs_by_form_key, target_form_key) {
            total += refs.len();
        }
    }
    total
}

fn collect_record_refs<'a>(items: &'a [ParsedItem], out: &mut Vec<&'a ParsedRecord>) {
    for item in items {
        match item {
            ParsedItem::Record(record) => out.push(record),
            ParsedItem::Group(group) => collect_record_refs(&group.children, out),
        }
    }
}

fn records_identical(a: &ParsedRecord, b: &ParsedRecord) -> bool {
    if a.flags != b.flags {
        return false;
    }
    if a.subrecords.len() != b.subrecords.len() {
        return false;
    }
    for (l, r) in a.subrecords.iter().zip(b.subrecords.iter()) {
        if !subrecords_identical(l, r) {
            return false;
        }
    }
    true
}

/// The counts and mesh names of a cell's `XCRI`. Their order numbers the merged objects for the visibility data; the
/// (reference, mesh) pairs after them do not.
fn merged_object_list(record: &ParsedRecord) -> Option<&[u8]> {
    let cell = Some(record).filter(|r| r.signature == "CELL")?;
    let data = cell.subrecords.iter().find(|s| s.signature == "XCRI")?.data.as_ref();
    let meshes = u32::from_le_bytes(*data.first_chunk()?) as usize;
    data.get(..meshes.checked_mul(4)?.checked_add(8)?)
}

fn subrecords_identical(a: &ParsedSubrecord, b: &ParsedSubrecord) -> bool {
    a.signature == b.signature && a.data.as_ref() == b.data.as_ref()
}

/// A Player Dialogue action (`ANAM` 3) closed by its empty `ANAM` with no `DTGT`.
fn scene_lacks_dialogue_target(subrecords: &[ParsedSubrecord]) -> bool {
    let (mut player_dialogue, mut has_target) = (false, false);
    for sub in subrecords {
        match (sub.signature.as_str(), sub.data.as_ref()) {
            ("ANAM", [low, high]) => (player_dialogue, has_target) = (u16::from_le_bytes([*low, *high]) == 3, false),
            ("ANAM", []) if player_dialogue && !has_target => return true,
            ("ANAM", []) => player_dialogue = false,
            ("DTGT", _) => has_target = true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_dialogue_action_without_its_target_is_flagged() {
        let sub = |signature: &str, data: &[u8]| ParsedSubrecord { signature: signature.into(), data: data.to_vec().into(), semantic_type: None };
        let action = |extra: &[&str]| {
            let mut subs = vec![sub("ANAM", &[3, 0]), sub("ALID", &[0; 4])];
            subs.extend(extra.iter().map(|s| sub(s, &[0; 4])));
            subs.push(sub("ANAM", &[]));
            subs
        };
        assert!(scene_lacks_dialogue_target(&action(&["PTOP"])));
        assert!(!scene_lacks_dialogue_target(&action(&["PTOP", "DTGT"])));
        assert!(!scene_lacks_dialogue_target(&[sub("ANAM", &[0, 0]), sub("DATA", &[0; 4]), sub("ANAM", &[])]), "only Player Dialogue actions carry one");
    }
}

fn run_structural_validation(
    handle_id: u64,
    load_order: &[(u64, String)],
    active_plugin: &ParsedPlugin,
) -> EspResult<Vec<Issue>> {
    let mut active_records = Vec::new();
    collect_record_refs(&active_plugin.root_items, &mut active_records);
    let active_refs = Arc::new(build_refs_section(active_plugin));
    let mut store = plugin_handle_store_ref().lock().unwrap();

    let mut target_index = TargetIndex { defined: HashMap::new(), active_overrides: HashMap::new() };
    let mut metas: HashMap<u64, PluginMeta> = HashMap::new();
    let mut name_to_handle: HashMap<String, u64> = HashMap::new();

    for (h, _name) in load_order {
        if let Some(slot) = store.get_mut(h) {
            let core = ensure_core_section(slot);
            let mut defined = HashMap::with_capacity(core.by_form_key.len());
            for entry in core.by_form_key.values() {
                if !entry.is_override {
                    defined.insert(entry.object_id, (entry.signature.clone(), entry.flags));
                } else if *h == handle_id {
                    target_index.active_overrides.insert(entry.raw_form_id, entry.flags);
                }
            }
            if core.form_ids_by_object_id.values().any(|ids| ids.len() > 1) {
                defined = first_defined_records(slot);
            }
            target_index.defined.insert(*h, defined);
            let masters_lower: Vec<String> = slot
                .parsed
                .header
                .masters
                .iter()
                .map(|m| m.to_ascii_lowercase())
                .collect();
            let meta = PluginMeta {
                name: slot.parsed.plugin_name.clone(),
                own_index: (slot.parsed.header.masters.len() & 0xFF) as u8,
                masters: slot.parsed.header.masters.clone(),
                masters_lower,
                is_master: slot.parsed.header.flags & HEADER_FLAG_MASTER != 0,
            };
            name_to_handle.insert(meta.name.to_ascii_lowercase(), *h);
            metas.insert(*h, meta);
        }
    }
    let active_meta = metas
        .get(&handle_id)
        .ok_or_else(|| EspError::key(format!("unknown plugin handle: {handle_id}")))?;

    let mut itm_master_records: HashMap<(u64, u32), ParsedRecord> = HashMap::new();
    for record in active_records.iter().filter(|r| !active_meta.is_master || merged_object_list(r).is_some()) {
        let high = ((record.form_id >> 24) & 0xFF) as usize;
        let Some(master_name) = active_meta.masters_lower.get(high) else {
            continue;
        };
        let Some(master_handle) = name_to_handle.get(master_name).copied() else {
            continue;
        };
        let Some(master_meta) = metas.get(&master_handle) else {
            continue;
        };
        if !master_meta.is_master {
            continue;
        }
        let object_id = record.form_id & 0x00FF_FFFF;
        let probe = ((master_meta.own_index as u32) << 24) | object_id;
        let Some(master_slot) = store.get_mut(&master_handle) else {
            continue;
        };
        let master_record = lazy_materialize_record(master_slot, probe)
            .or_else(|| lazy_materialize_record(master_slot, record.form_id))
            .or_else(|| {
                let records = ensure_records_section(master_slot);
                records
                    .record(&master_slot.parsed, probe)
                    .or_else(|| records.record(&master_slot.parsed, record.form_id))
                    .cloned()
            });
        if let Some(master_record) = master_record {
            itm_master_records.insert((master_handle, object_id), master_record);
        }
    }
    drop(store);

    let refs_by_handle = HashMap::from([(handle_id, active_refs)]);

    // Schema for reference-target-type checks. Best-effort: if the game is unset or unsupported they are skipped
    // (missing-master, UDR and ITM checks still run).
    let schema = active_plugin
        .game
        .as_deref()
        .filter(|g| !g.is_empty())
        .and_then(|g| compiled_schema_for_game(g).ok());
    let game = active_plugin.game.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    let quest_overlay = matches!(game.as_str(), "fo4" | "fo76" | "starfield");

    // A localized plugin's lstrings must resolve in its own string tables (xEdit
    // "lstring ID [..] could not be resolved"). Without tables on disk there is nothing to
    // check against, so the check is skipped rather than flagging every string.
    let localized = active_plugin.header.flags & HEADER_FLAG_LOCALIZED != 0;
    let string_ids: Option<HashMap<u32, String>> = localized
        .then(|| {
            let dir = std::path::Path::new(&active_plugin.file_path)
                .parent()
                .map(|p| p.join("Strings"))
                .unwrap_or_default();
            load_string_tables(&active_plugin.plugin_name, &dir, Some("en"))
        })
        .filter(|ids| !ids.is_empty());
    let master_routes = active_meta
        .masters_lower
        .iter()
        .map(|name| name_to_handle.get(name).and_then(|h| Some((*h, metas.get(h)?.own_index))))
        .collect();
    let linked = LinkedRecords::new(&active_records, &active_plugin.root_items, master_routes, localized, string_ids.as_ref());

    let mut issues = Vec::new();

    for master in &active_meta.masters_lower {
        if !name_to_handle.contains_key(master) {
            issues.push(Issue {
                severity: "error",
                category: "missing_master",
                plugin_handle: handle_id,
                plugin_name: active_meta.name.clone(),
                message: format!("Master '{master}' is not loaded"),
                form_id: None,
                path: None,
                signature: None,
            });
        }
    }

    use rayon::prelude::*;
    let per_record_issues: Vec<Vec<Issue>> = active_records
        .par_iter()
        .map(|record| {
            let record = *record;
            let mut record_issues = Vec::new();
            if let Some(pe) = &record.parse_error {
                record_issues.push(Issue {
                    severity: "error",
                    category: "parse_error",
                    plugin_handle: handle_id,
                    plugin_name: active_meta.name.clone(),
                    message: format!("Parse error in {}: {pe}", record.signature.as_str()),
                    form_id: Some(record.form_id),
                    path: None,
                    signature: Some(record.signature.to_string()),
                });
            }

            let specs = bound_subrecord_specs(record, schema.as_deref());
            let specs = specs.as_deref();
            let record_sig = record.signature.as_str();
            // `tail` follows the record signature in xEdit's wording: `\ path -> message`.
            let mut push = |category: &'static str, tail: String| {
                record_issues.push(Issue {
                    severity: "error",
                    category,
                    plugin_handle: handle_id,
                    plugin_name: active_meta.name.clone(),
                    message: format!("{record_sig} {tail}"),
                    form_id: Some(record.form_id),
                    path: None,
                    signature: Some(record.signature.to_string()),
                });
            };

            if record_sig == "SCEN" && scene_lacks_dialogue_target(&record.subrecords) {
                push("scene_dialogue_target", "\\ Actions -> Player Dialogue action has no DTGT (Dialogue Target Actor)".to_string());
            }

            // xEdit `TwbMainRecord.GetCheck`: a deleted record holds nothing but (for a placed reference) its base.
            if record.flags & RECORD_FLAG_DELETED != 0 {
                let placed = matches!(
                    record_sig,
                    "REFR" | "ACHR" | "PGRE" | "PMIS" | "PHZD" | "PARW" | "PBAR" | "PBEA" | "PCON" | "PFLA"
                );
                let names: Vec<&str> = record
                    .subrecords
                    .iter()
                    .enumerate()
                    .filter(|(_, sub)| !(placed && sub.signature == "NAME"))
                    .map(|(i, sub)| {
                        specs
                            .and_then(|s| s[i])
                            .and_then(|s| s.display_label.as_deref())
                            .unwrap_or(sub.signature.as_str())
                    })
                    .collect();
                if !names.is_empty() {
                    push("field_error", format!("-> Record marked as deleted, but contains: {}", names.join(", ")));
                }
            }

            // Every FormID the record holds, wherever the schema puts it: unresolved, wrong target type, NULL where NULL is
            // not allowed, non-persistent target. Mirrors xEdit `TwbFormIDChecked.Check` (wbInterface.pas).
            let resolve = |raw: u32| target_index.resolve(raw, active_meta, &metas, &name_to_handle, handle_id);
            let mut sites = Vec::new();
            let mut findings = Vec::new();
            let editor_id = record
                .subrecords
                .iter()
                .find(|s| s.signature == "EDID")
                .and_then(|s| std::str::from_utf8(&s.data).ok());
            // `wbConditionQuestOverlay` swaps a NULL quest for the owning one: the QUST itself,
            // SCEN.PNAM, PACK.QNAM or the INFO's DIAL.QNAM. Without one it stays NULL.
            let owner = linked.owner_quest(record);
            let quest_overlay = quest_overlay && owner.flatten().is_some_and(|q| q != 0);
            let mut action_type: Option<&str> = None;
            for (index, sub) in record.subrecords.iter().enumerate() {
                let mut spec = specs.and_then(|s| s[index]);
                // SCEN actions flatten their per-type arms into one scope, so the order walk
                // binds HTID to whichever arm it meets first (Player Headtracking, the "End
                // Scene Say Greeting" marker). xEdit picks the arm by the action's Type: in a
                // Radio action HTID is the "Play Sound" FormID, and an empty one is too short.
                if let (Some(schema), Some(bound)) = (schema.as_ref(), spec) {
                    if let Some(enum_ref) = bound.enum_ref.as_deref().filter(|_| bound.arm_start || bound.element_len.is_some()) {
                        action_type = schema
                            .enums
                            .get(enum_ref)
                            .zip(sub.data.first())
                            .and_then(|(e, &v)| e.label_for_value(v as i128));
                    }
                    if action_type == Some("Radio") && bound.scope_id.is_some() && bound.codec.as_deref() != Some("formid") {
                        if let Some(sound) = schema.records[record_sig].subrecords.iter().find(|s| {
                            s.id == bound.id && s.scope_id == bound.scope_id && s.codec.as_deref() == Some("formid")
                        }) {
                            spec = Some(sound);
                        }
                    }
                }
                if let (Some(ids), Some(spec)) = (string_ids.as_ref(), spec)
                    && let Some(id) = lstring_id(sub, spec, editor_id, (&record.subrecords[..index], specs.map(|s| &s[..index])), record.form_version)
                    && id != 0
                    && !ids.contains_key(&id)
                {
                    push(
                        "field_error",
                        format!("\\ {} -> lstring ID [{id:08X}] could not be resolved", site_path(sub, Some(spec), &SiteLabel::Whole)),
                    );
                }
                sites.clear();
                match spec {
                    Some(spec) => subrecord_formid_sites(
                        record_sig,
                        sub,
                        spec,
                        (&record.subrecords[..index], specs.map(|s| &s[..index])),
                        record.form_version,
                        quest_overlay,
                        schema.as_deref(),
                        &mut sites,
                        &mut findings,
                    ),
                    None => heuristic_sites(sub, &mut sites),
                }
                for finding in findings.drain(..) {
                    let message = match &finding.link {
                        Some(link) => match linked.check(link, owner) {
                            Some(message) => message,
                            None => continue,
                        },
                        None => finding.message,
                    };
                    push("field_error", format!("\\ {} -> {message}", finding.path));
                }
                // A scope flattens union arms (SCEN action types) into one list, so a
                // signature shared by several arms may target any of them.
                let arms = || -> Vec<_> {
                    match (schema.as_ref(), spec.filter(|s| s.scope_id.is_some())) {
                        (Some(schema), Some(bound)) => schema.records[record_sig]
                            .subrecords
                            .iter()
                            .filter(|s| s.id == bound.id && s.scope_id == bound.scope_id && !std::ptr::eq(*s, bound))
                            .filter_map(CompiledSchema::allowed_targets_for_spec)
                            .collect(),
                        _ => Vec::new(),
                    }
                };
                for site in &sites {
                    // xEdit reports no NULL QUST.ALFR (0 of 37 in the Starfield/FO76 logs) although
                    // its list has no NULL; the reason is not in the definitions, so this follows the logs.
                    if sub.signature == "ALFR" && site.raw == 0 {
                        continue;
                    }
                    let fallback = match (&site.targets, spec, schema.as_ref()) {
                        (None, None, Some(schema)) => schema.allowed_targets(record_sig, sub.signature.as_str()),
                        _ => None,
                    };
                    let targets = site.targets.as_ref().or(fallback.as_ref());
                    let mut finding = check_formid(site.raw, targets, &[], site.persistent, resolve);
                    // Only a finding needs the other arms (they can only clear it).
                    if finding.is_some() && matches!(site.label, SiteLabel::Whole) {
                        finding = check_formid(site.raw, targets, &arms(), site.persistent, resolve);
                    }
                    if let Some((category, message)) = finding {
                        push(category, format!("\\ {} -> {message}", site_path(sub, spec, &site.label)));
                    }
                }
            }

            // xEdit instantiates a missing required member zero-filled and checks it
            // (NPC_ CNAM -> "Found a NULL reference, expected: CLAS").
            let record_spec = schema.as_ref().and_then(|s| s.records.get(record_sig));
            // shortcut: the schema has no required flag on scopes. The required FormID-keyed scopes in
            // wbDefinitionsFO4.pas are `wbEffectsReq` (ALCH, ENCH, INGR, SPEL) and SCOL's Parts; xEdit
            // instantiates one element and checks its first member. Add a row if another turns up.
            let required_scope = match record_sig {
                "ALCH" | "ENCH" | "INGR" | "SPEL" => Some(("EFID", "Effects \\ Effect \\ ")),
                "SCOL" => Some(("ONAM", "Parts \\ Part \\ ")),
                _ => None,
            }
            .filter(|(key, _)| !record.subrecords.iter().any(|s| s.signature == *key));
            let required_specs = record_spec
                .filter(|_| record.flags & RECORD_FLAG_DELETED == 0)
                .into_iter()
                .flat_map(|r| {
                    r.subrecords.iter().filter(|s| {
                        // xEdit's `.SetRequired` (schema `required`) and the positional aRequired
                        // (`check_required`) set the same defRequired (NPC_ RNAM is the former).
                        ((s.check_required || s.required) && s.scope_id.is_none())
                            || required_scope.is_some_and(|(key, _)| s.id == key)
                    })
                });
            for spec in required_specs {
                if record.subrecords.iter().any(|s| s.signature == spec.id.as_str()) {
                    continue;
                }
                let zero_width = match spec.codec.as_deref() {
                    Some("formid_array") => labelled_elements(record_sig, spec.id.as_str()).map(|(_, names)| 4 * names.len()),
                    codec => codec.filter(|c| *c == "formid" || c.starts_with("struct:")).and_then(codec_width),
                };
                let Some(width) = zero_width else { continue };
                let sub = ParsedSubrecord {
                    signature: spec.id.as_str().into(),
                    data: vec![0u8; width].into(),
                    semantic_type: None,
                };
                sites.clear();
                subrecord_formid_sites(record_sig, &sub, spec, (&[], None), record.form_version, quest_overlay, schema.as_deref(), &mut sites, &mut findings);
                findings.clear();
                for site in &sites {
                    if let Some((category, message)) = check_formid(0, site.targets.as_ref(), &[], false, resolve) {
                        let scope = required_scope.filter(|_| spec.scope_id.is_some()).map_or("", |(_, path)| path);
                        push(category, format!("\\ {scope}{} -> {message}", site_path(&sub, Some(spec), &site.label)));
                    }
                }
            }

            // UDR: deleted record still referenced.
            if record.flags & RECORD_FLAG_DELETED != 0 {
                let active_plugin_name: Arc<str> = Arc::from(active_meta.name.as_str());
                let target_form_key = resolve_form_id_to_form_key(
                    record.form_id,
                    &active_plugin_name,
                    &active_meta.masters,
                );
                let count = count_inbound_refs(target_form_key.render().as_str(), &refs_by_handle);
                if count > 0 {
                    record_issues.push(Issue {
                        severity: "warning",
                        category: "udr",
                        plugin_handle: handle_id,
                        plugin_name: active_meta.name.clone(),
                        message: format!(
                            "Deleted record 0x{:08X} is still referenced by {count} record(s)",
                            record.form_id
                        ),
                        form_id: Some(record.form_id),
                        path: None,
                        signature: Some(record.signature.to_string()),
                    });
                }
            }

            // The override keeps the master's list even where an earlier mod rebuilt it, and that mod's visibility data
            // then hides the wrong objects.
            if let Some(list) = merged_object_list(record) {
                let master = active_meta.masters_lower.get((record.form_id >> 24) as usize).and_then(|name| name_to_handle.get(name));
                let original = master.and_then(|h| itm_master_records.get(&(*h, record.form_id & 0x00FF_FFFF)));
                if original.and_then(merged_object_list) == Some(list) {
                    record_issues.push(Issue {
                        severity: "warning",
                        category: "ck_compatibility",
                        plugin_handle: handle_id,
                        plugin_name: active_meta.name.clone(),
                        message: format!(
                            "CELL 0x{:08X} copies its master's merged object list: leave XCRI and XPRI out and keep VISI and PCMB, \
                             or objects vanish beside a mod that rebuilt this cell's previs",
                            record.form_id
                        ),
                        form_id: Some(record.form_id),
                        path: None,
                        signature: Some(record.signature.to_string()),
                    });
                }
            }

            // ITM: only meaningful for non-master plugins overriding a master.
            if !active_meta.is_master {
                let high = ((record.form_id >> 24) & 0xFF) as u8;
                if (high as usize) < active_meta.masters_lower.len() {
                    let master_name = &active_meta.masters_lower[high as usize];
                    if let Some(other_handle) = name_to_handle.get(master_name) {
                        if let Some(other_meta) = metas.get(other_handle) {
                            if other_meta.is_master {
                                let object_id = record.form_id & 0x00FF_FFFF;
                                if let Some(other_record) =
                                    itm_master_records.get(&(*other_handle, object_id))
                                {
                                    if records_identical(record, other_record) {
                                        record_issues.push(Issue {
                                            severity: "info",
                                            category: "itm",
                                            plugin_handle: handle_id,
                                            plugin_name: active_meta.name.clone(),
                                            message: format!(
                                                "{} 0x{:08X} is identical to master ({})",
                                                record.signature.as_str(),
                                                record.form_id,
                                                other_meta.name
                                            ),
                                            form_id: Some(record.form_id),
                                            path: None,
                                            signature: Some(record.signature.to_string()),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            record_issues
        })
        .collect();
    issues.extend(per_record_issues.into_iter().flatten());

    Ok(issues)
}

fn issue_to_payload(issue: &Issue) -> IssuePayload {
    (
        issue.severity.to_string(),
        issue.category.to_string(),
        issue.plugin_handle,
        issue.plugin_name.clone(),
        issue.message.clone(),
        issue.form_id,
        issue.path.clone(),
        issue.signature.clone(),
    )
}

/// Walks the plugin tree element-by-element and emits xEdit-parity issues: everything `validate_plugin_native`
/// emits plus schema-driven subrecord ordering and unused-data warnings.
pub fn validate_plugin_deep_native(
    handle_id: u64,
    load_order: Vec<(u64, String)>,
) -> EspResult<Vec<IssuePayload>> {
    use crate::validate_walker::walk_and_check;

    let (structural_issues, walker_issues) = (move || -> EspResult<_> {
        let plugin = {
            let store = plugin_handle_store_ref().lock().unwrap();
            store
                .get(&handle_id)
                .ok_or_else(|| EspError::key(format!("unknown plugin handle: {handle_id}")))?
                .parsed
                .clone()
        };
        let structural_issues = run_structural_validation(handle_id, &load_order, &plugin)?;
        let game_str = plugin.game.as_deref().unwrap_or("");
        let schema = compiled_schema_for_game(game_str)?;
        let load_index = load_order
            .iter()
            .position(|(h, _)| *h == handle_id)
            .unwrap_or(0);
        let mut out = Vec::new();
        walk_and_check(&plugin, load_index, handle_id, &schema, &mut out);
        Ok((structural_issues, out))
    })()?;

    let mut payload = Vec::with_capacity(structural_issues.len() + walker_issues.len());
    payload.extend(structural_issues.iter().map(issue_to_payload));
    payload.extend(walker_issues.iter().map(walker_issue_to_payload));
    Ok(payload)
}

fn walker_issue_to_payload(issue: &crate::validate_walker::WalkerIssue) -> IssuePayload {
    (
        issue.severity.to_string(),
        issue.category.to_string(),
        issue.plugin_handle,
        issue.plugin_name.clone(),
        issue.message.clone(),
        issue.form_id,
        issue.path.clone(),
        issue.signature.clone(),
    )
}
