//! Element-recursive walker for xEdit-parity error checking.
//!
//! Mirrors `CheckForErrorsLinear` in `refs/xedit/xEdit/xeMainForm.pas:3212`. Builds xEdit-format paths while
//! descending the parsed plugin tree and runs per-element checks.

#[derive(Default)]
pub(crate) struct PathBuilder {
    components: Vec<String>,
}

impl PathBuilder {
    pub fn new() -> Self {
        Self {
            components: Vec::new(),
        }
    }

    pub fn push(&mut self, component: String) {
        self.components.push(component);
    }

    pub fn pop(&mut self) {
        self.components.pop();
    }

    /// Render as xEdit-format path: components joined with ` \ ` and a leading ` \ `.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for c in &self.components {
            out.push_str(" \\ ");
            out.push_str(c);
        }
        out
    }
}

use crate::plugin_runtime::{ParsedGroup, ParsedItem, ParsedPlugin, ParsedRecord, ParsedSubrecord};

fn group_label_as_u32(group: &ParsedGroup) -> u32 {
    u32::from_le_bytes(group.label)
}

fn group_label_as_sig(group: &ParsedGroup) -> Option<String> {
    if group.label.iter().all(|b| (0x20..=0x7E).contains(b)) {
        Some(String::from_utf8_lossy(&group.label).into_owned())
    } else {
        None
    }
}

fn editor_id(record: &ParsedRecord) -> Option<String> {
    for sub in &record.subrecords {
        if sub.signature.as_str() == "EDID" {
            let bytes = sub.data.as_ref();
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            return Some(String::from_utf8_lossy(&bytes[..end]).into_owned());
        }
    }
    None
}

/// Format a GRUP child label for a top-level group: `[N] GRUP Top "SIG"`.
pub(crate) fn group_label(group: &ParsedGroup, index: usize) -> String {
    match group.group_type {
        0 => {
            let sig = group_label_as_sig(group).unwrap_or_else(|| "????".to_string());
            format!("[{index}] GRUP Top \"{sig}\"")
        }
        _ => group_label_with_parent(group, index, None),
    }
}

/// Without a parent record (nested groups whose preceding sibling isn't tracked yet) the label is generic.
pub(crate) fn group_label_with_parent(
    group: &ParsedGroup,
    index: usize,
    parent: Option<&ParsedRecord>,
) -> String {
    let fid = group_label_as_u32(group);
    match group.group_type {
        1 => {
            if let Some(p) = parent {
                let edid = editor_id(p).unwrap_or_else(|| "<unknown>".to_string());
                format!(
                    "[{index}] GRUP World Children of {edid} [{}:{:08X}]",
                    p.signature.as_str(),
                    fid
                )
            } else {
                format!("[{index}] GRUP World Children of [{:08X}]", fid)
            }
        }
        2 => format!("[{index}] GRUP Interior Cell Block {}", fid),
        3 => format!("[{index}] GRUP Interior Cell Sub-Block {}", fid),
        4 => {
            // Label bytes are i16 Y, i16 X; xEdit displays X then Y.
            let y = i16::from_le_bytes([group.label[0], group.label[1]]);
            let x = i16::from_le_bytes([group.label[2], group.label[3]]);
            format!("[{index}] GRUP Exterior Cell Block {x}, {y}")
        }
        5 => {
            let y = i16::from_le_bytes([group.label[0], group.label[1]]);
            let x = i16::from_le_bytes([group.label[2], group.label[3]]);
            format!("[{index}] GRUP Exterior Cell Sub-Block {x}, {y}")
        }
        6 => {
            if let Some(p) = parent {
                let edid = editor_id(p).unwrap_or_else(|| "<unknown>".to_string());
                format!(
                    "[{index}] GRUP Cell Children of {edid} [{}:{:08X}]",
                    p.signature.as_str(),
                    fid
                )
            } else {
                format!("[{index}] GRUP Cell Children of [{:08X}]", fid)
            }
        }
        7 => {
            if let Some(p) = parent {
                let edid = editor_id(p).unwrap_or_else(|| "<unknown>".to_string());
                format!(
                    "[{index}] GRUP Topic Children of {edid} [{}:{:08X}]",
                    p.signature.as_str(),
                    fid
                )
            } else {
                format!("[{index}] GRUP Topic Children of [{:08X}]", fid)
            }
        }
        8 => {
            if let Some(p) = parent {
                let edid = editor_id(p).unwrap_or_else(|| "<unknown>".to_string());
                format!(
                    "[{index}] GRUP Cell Persistent Children of {edid} [{}:{:08X}]",
                    p.signature.as_str(),
                    fid
                )
            } else {
                format!("[{index}] GRUP Cell Persistent Children of [{:08X}]", fid)
            }
        }
        9 => {
            if let Some(p) = parent {
                let edid = editor_id(p).unwrap_or_else(|| "<unknown>".to_string());
                format!(
                    "[{index}] GRUP Cell Temporary Children of {edid} [{}:{:08X}]",
                    p.signature.as_str(),
                    fid
                )
            } else {
                format!("[{index}] GRUP Cell Temporary Children of [{:08X}]", fid)
            }
        }
        _ => format!("[{index}] GRUP type {} [{:08X}]", group.group_type, fid),
    }
}

pub(crate) fn record_label(record: &ParsedRecord, index: usize) -> String {
    format!(
        "[{}] [{}:{:08X}]",
        index,
        record.signature.as_str(),
        record.form_id
    )
}

pub(crate) fn subrecord_label(
    sub: &ParsedSubrecord,
    index: usize,
    display_label: Option<&str>,
) -> String {
    match display_label {
        Some(label) => format!("[{}] {} - {}", index, sub.signature.as_str(), label),
        None => format!("[{}] {}", index, sub.signature.as_str()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VisitedKind {
    Group,
    Record,
    Subrecord,
}

pub(crate) enum WalkContext<'a> {
    Group,
    Record(&'a ParsedRecord),
    Subrecord {
        record: &'a ParsedRecord,
        sub: &'a ParsedSubrecord,
        index: usize,
    },
}

/// Calls `visitor(path, kind, ctx)` for each group, record and subrecord, before descending (a group's visit
/// fires before its children).
pub(crate) fn walk_plugin<F>(plugin: &ParsedPlugin, plugin_load_index: usize, visitor: &mut F)
where
    F: FnMut(&PathBuilder, VisitedKind, WalkContext<'_>),
{
    let mut path = PathBuilder::new();
    path.push(format!("[{:02}] {}", plugin_load_index, plugin.plugin_name));

    for (i, item) in plugin.root_items.iter().enumerate() {
        walk_item(item, i, None, &mut path, visitor);
    }
}

fn walk_item<F>(
    item: &ParsedItem,
    index: usize,
    preceding_record: Option<&ParsedRecord>,
    path: &mut PathBuilder,
    visitor: &mut F,
) where
    F: FnMut(&PathBuilder, VisitedKind, WalkContext<'_>),
{
    match item {
        ParsedItem::Group(g) => {
            let label = if g.group_type == 0 {
                group_label(g, index)
            } else {
                group_label_with_parent(g, index, preceding_record)
            };
            path.push(label);
            visitor(path, VisitedKind::Group, WalkContext::Group);
            // The standard layout is `[Record, Group]` pairs; remember the last record so a child group can name its parent.
            let mut last_record: Option<&ParsedRecord> = None;
            for (i, child) in g.children.iter().enumerate() {
                walk_item(child, i, last_record, path, visitor);
                if let ParsedItem::Record(r) = child {
                    last_record = Some(r);
                }
            }
            path.pop();
        }
        ParsedItem::Record(r) => {
            path.push(record_label(r, index));
            visitor(path, VisitedKind::Record, WalkContext::Record(r));
            for (i, sub) in r.subrecords.iter().enumerate() {
                path.push(subrecord_label(sub, i, None));
                visitor(
                    path,
                    VisitedKind::Subrecord,
                    WalkContext::Subrecord {
                        record: r,
                        sub,
                        index: i,
                    },
                );
                path.pop();
            }
            path.pop();
        }
    }
}

use crate::plugin_runtime::{CompiledSchema, SchemaEnumJson, SchemaSubrecordJson};

fn augment_last_component_with_label(rendered: &str, label: Option<&str>) -> String {
    let Some(label) = label else {
        return rendered.to_string();
    };
    format!("{rendered} - {label}")
}

pub(crate) struct WalkerIssue {
    pub severity: &'static str,
    pub category: &'static str,
    pub plugin_handle: u64,
    pub plugin_name: String,
    pub message: String,
    pub form_id: Option<u32>,
    pub path: Option<String>,
    pub signature: Option<String>,
}

pub(crate) fn walk_and_check(
    plugin: &ParsedPlugin,
    plugin_load_index: usize,
    plugin_handle: u64,
    schema: &CompiledSchema,
    out: &mut Vec<WalkerIssue>,
) {
    let mut seen = std::collections::HashMap::new();
    let mut bindings: Vec<Option<usize>> = Vec::new();
    let mut visitor =
        |path: &PathBuilder, kind: VisitedKind, ctx: WalkContext<'_>| match (kind, ctx) {
            (VisitedKind::Record, WalkContext::Record(r)) => {
                if let Some(first_path) = seen.insert(r.form_id, path.render()) {
                    out.push(WalkerIssue {
                        severity: "error",
                        category: "duplicate_form_id",
                        plugin_handle,
                        plugin_name: plugin.plugin_name.clone(),
                        message: format!("Duplicate FormID {:08X}; earlier record at {first_path}", r.form_id),
                        form_id: Some(r.form_id),
                        path: Some(path.render()),
                        signature: Some(r.signature.to_string()),
                    });
                }
                let record_spec = schema.records.get(r.signature.as_str());
                bindings.clear();
                if let Some(spec) = record_spec {
                    let (order_errors, bound) =
                        record_subrecord_order_walk(r, spec.allow_unordered, &spec.subrecords);
                    bindings = bound;
                    for msg in order_errors {
                        out.push(WalkerIssue {
                            severity: "error",
                            category: "field_error",
                            plugin_handle,
                            plugin_name: plugin.plugin_name.clone(),
                            message: msg,
                            form_id: Some(r.form_id),
                            path: Some(path.render()),
                            signature: Some(r.signature.to_string()),
                        });
                    }
                    // Record-header flags. xEdit: "<record> \ Record Header \ Record Flags -> <Unknown: N $H>". No record_flags
                    // means not modelled, so nothing is emitted (never flag what we didn't capture).
                    if let Some(message) = record_flag_error(r, spec) {
                        out.push(WalkerIssue {
                            severity: "error",
                            category: "unknown_flag",
                            plugin_handle,
                            plugin_name: plugin.plugin_name.clone(),
                            message,
                            form_id: Some(r.form_id),
                            path: Some(format!(
                                "{} \\ Record Header \\ Record Flags",
                                path.render()
                            )),
                            signature: Some(r.signature.to_string()),
                        });
                    }
                }
            }
            (VisitedKind::Subrecord, WalkContext::Subrecord { record, sub, index }) => {
                if record.signature == "CELL" && sub.signature == "XCRI"
                    && matches!(plugin.game.as_deref(), Some("fo4" | "fo76"))
                {
                    let decoded = if plugin.game.as_deref() == Some("fo76") {
                        crate::xcri::decode_fo76(&sub.data)
                    } else {
                        crate::xcri::decode_fo4(&sub.data)
                    };
                    if decoded.is_none() {
                        out.push(WalkerIssue {
                            severity: "error", category: "data_size", plugin_handle,
                            plugin_name: plugin.plugin_name.clone(),
                            message: "Invalid XCRI counts or payload length".to_string(),
                            form_id: Some(record.form_id), path: Some(path.render()),
                            signature: Some(record.signature.to_string()),
                        });
                    }
                    return;
                }
                let record_spec = schema.records.get(record.signature.as_str());
                let bound = bindings.get(index).copied().flatten();
                let sub_spec = record_spec.and_then(|rs| bound_or_fitting_spec(&rs.subrecords, bound, sub));
                if let Some(spec) = sub_spec {
                    let labeled_path = || {
                        augment_last_component_with_label(
                            &path.render(),
                            spec.display_label.as_deref(),
                        )
                    };
                    if subrecord_unused_byte_count(sub, spec).is_some() {
                        let warning_path = labeled_path();
                        out.push(WalkerIssue {
                            severity: "error",
                            category: "field_error",
                            plugin_handle,
                            plugin_name: plugin.plugin_name.clone(),
                            message: format!("<Warning: Unused data in: {warning_path}>"),
                            form_id: Some(record.form_id),
                            path: Some(path.render()),
                            signature: Some(record.signature.to_string()),
                        });
                    }
                    // Unknown flags, unknown enums and short members of every struct member, via the shared keystone layout so
                    // detection covers the same fields conv-flags masks and conv-refs FK-validates (subrecord-level and struct-nested
                    // fields, union variants resolved by form_version).
                    for member in struct_member_errors(
                        record.signature.as_str(),
                        sub,
                        Some(spec),
                        bound.is_some(),
                        record.form_version,
                        schema,
                    ) {
                        out.push(WalkerIssue {
                            severity: member.severity,
                            category: member.category,
                            plugin_handle,
                            plugin_name: plugin.plugin_name.clone(),
                            message: member.message,
                            form_id: Some(record.form_id),
                            path: Some(labeled_path()),
                            signature: Some(record.signature.to_string()),
                        });
                    }
                }
            }
            _ => {}
        };
    walk_plugin(plugin, plugin_load_index, &mut visitor);
}

#[cfg(test)]
pub(crate) fn walk_and_check_for_test(
    plugin: &ParsedPlugin,
    plugin_load_index: usize,
    schema: &CompiledSchema,
) -> Vec<String> {
    let mut issues = Vec::new();
    walk_and_check(plugin, plugin_load_index, 1, schema, &mut issues);
    issues.into_iter().map(|i| i.message).collect()
}

/// xEdit's cursor model: walks the actual subrecords, advancing an expected-def-pos cursor through the schema's
/// declared sequence. Errors on a subrecord whose signature is unknown or appears before the cursor.
#[cfg(test)]
pub(crate) fn subrecord_order_errors(
    record: &ParsedRecord,
    specs: &[SchemaSubrecordJson],
) -> Vec<String> {
    subrecord_order_walk(record, specs).0
}

/// `subrecord_order_errors` plus the schema position each subrecord matched (`None` when reported out of order),
/// so per-subrecord checks use the occurrence it actually sits in, not the first spec sharing its signature
/// (SCEN.PNAM, PACK.CNAM, REFR.INAM).
pub(crate) fn subrecord_order_walk(
    record: &ParsedRecord,
    specs: &[SchemaSubrecordJson],
) -> (Vec<String>, Vec<Option<usize>>) {
    #[derive(Clone, Copy)]
    struct ActiveScope {
        start: usize,
        end: usize,
        next: usize,
        anchor_count: usize,
        batched: bool,
        poisoned: bool,
        /// The element's end marker was read: only its anchor may follow in scope.
        closed: bool,
    }

    let mut errors = Vec::new();
    let mut bound: Vec<Option<usize>> = Vec::with_capacity(record.subrecords.len());
    let mut cursor: usize = 0;
    let mut active_scope: Option<ActiveScope> = None;
    let record_sig = record.signature.as_str();

    for sub in &record.subrecords {
        let sub_sig = sub.signature.as_str();
        if let Some(scope) = active_scope
            && scope.closed
            && sub_sig != specs[scope.start].id.as_str()
        {
            cursor = scope.end;
            active_scope = None;
        }
        if let Some(scope) = active_scope {
            // QUST aliases are a union array in fill order, not three arrays
            // grouped by type. A completed alias may be followed by any type.
            if is_qust_alias_scope(record_sig, specs, scope.start)
                && qust_alias_anchor(sub_sig).is_some()
                && !scope.poisoned
                && scope.next > scope.start
                && matches!(specs[scope.next - 1].id.as_str(), "ALED" | "ALCS" | "ALMI")
            {
                if let Some(pos) = specs.iter().position(|spec| {
                    spec.scope_id.as_deref() == Some("aliases") && spec.id.as_str() == sub_sig
                }) {
                    let (start, end) = scope_segment_bounds(record_sig, specs, pos);
                    active_scope = Some(ActiveScope {
                        start,
                        end,
                        next: start + 1,
                        anchor_count: 1,
                        batched: false,
                        poisoned: false,
                        closed: false,
                    });
                    bound.push(Some(pos));
                    continue;
                }
            }
            let anchor_sig = specs[scope.start].id.as_str();
            // An empty subrecord sharing the anchor's signature closes the element
            // (SCEN action-end ANAM, phase-end HNAM) rather than starting a new one.
            let end_marker = (scope.next..scope.end).find(|&i| {
                specs[i].id.as_str() == sub_sig
                    && specs[i].codec.as_deref() == Some("empty")
                    && sub.data.is_empty()
            });
            if let Some(pos) = end_marker.filter(|_| sub_sig == anchor_sig) {
                active_scope = Some(ActiveScope { next: pos + 1, closed: pos + 1 == scope.end, ..scope });
                bound.push(Some(pos));
                continue;
            }
            // A repeat of a nested array element's first subrecord (a condition's
            // CTDA, a package's data-input UNAM) starts that element again.
            let restart = (scope.start + 1..scope.next)
                .rev()
                .find(|&i| {
                    specs[i].id.as_str() == sub_sig
                        && specs[i].element_len.is_some_and(|len| scope.next <= i + len)
                });
            if let Some(pos) = restart {
                active_scope = Some(ActiveScope { next: pos + 1, poisoned: false, ..scope });
                bound.push(Some(pos));
                continue;
            }
            // A later member sharing the anchor's signature (WRLD WLEV Dimension, then Cell Data) is
            // that member, not a new element, when only it can hold the payload.
            let later_member = (sub_sig == anchor_sig && !spec_fits_payload(&specs[scope.start], sub.data.len()))
                .then(|| {
                    (scope.next..scope.end)
                        .find(|&i| specs[i].id.as_str() == sub_sig && spec_fits_payload(&specs[i], sub.data.len()))
                })
                .flatten();
            if let Some(pos) = later_member {
                active_scope = Some(ActiveScope { next: pos + 1, ..scope });
                bound.push(Some(pos));
                continue;
            }
            if sub_sig == anchor_sig {
                active_scope = Some(ActiveScope {
                    next: scope.start + 1,
                    anchor_count: scope.anchor_count + 1,
                    batched: false,
                    poisoned: false,
                    closed: false,
                    ..scope
                });
                bound.push(Some(scope.start));
                continue;
            }

            // A scoped array may contain a nested repeating element whose anchor isn't the scope's first member. Only known
            // nested anchors are re-matched, so genuine de-interleaving of one struct's children (SPEL EFID/EFIT) is still caught.
            if let Some(pos) = (scope.start..scope.end).find(|&i| {
                specs[i].id.as_str() == sub_sig
                    && scope_repeating_element_anchor(
                        record_sig,
                        specs[i].scope_id.as_deref(),
                        sub_sig,
                        specs,
                        scope.start,
                        scope.end,
                        scope.next,
                    )
            }) {
                active_scope = Some(ActiveScope {
                    next: pos + 1,
                    poisoned: false,
                    ..scope
                });
                bound.push(Some(pos));
                continue;
            }

            if scope.next < scope.end {
                if qust_nested_condition_missing_parent(
                    record_sig,
                    specs[scope.start].scope_id.as_deref(),
                    sub_sig,
                    specs,
                    scope.start,
                    scope.end,
                    scope.next,
                ) {
                    errors.push(subrecord_order_error_message(record_sig, sub_sig));
                    bound.push(None);
                    active_scope = Some(ActiveScope {
                        poisoned: true,
                        ..scope
                    });
                    continue;
                }
                if is_qust_alias_scope(record_sig, specs, scope.start)
                    && qust_alias_anchor(sub_sig).is_some()
                {
                    if scope.poisoned {
                        errors.push(subrecord_order_error_message(record_sig, sub_sig));
                        bound.push(None);
                        active_scope = Some(ActiveScope {
                            poisoned: true,
                            ..scope
                        });
                        continue;
                    }
                } else {
                    if scope.batched
                        && qust_alias_scoped_sig(specs, sub_sig)
                        && !qust_reference_alias_batched_child(sub_sig)
                    {
                        errors.push(subrecord_order_error_message(record_sig, sub_sig));
                        bound.push(None);
                        active_scope = Some(ActiveScope {
                            poisoned: true,
                            ..scope
                        });
                        continue;
                    }

                    // A flattened union (SCEN actions) repeats a signature with different sizes: prefer the spec
                    // the payload fits, as the decoder does.
                    let scoped_pos = specs
                        .get(scope.next..scope.end)
                        .and_then(|tail| {
                            let same_sig = |s: &SchemaSubrecordJson| s.id.as_str() == sub_sig;
                            tail.iter()
                                .position(|s| same_sig(s) && spec_fits_payload(s, sub.data.len()))
                                .or_else(|| tail.iter().position(same_sig))
                        })
                        .map(|i| i + scope.next);
                    if let Some(pos) = scoped_pos {
                        if race_body_data_forward_jump_crosses_section_anchor(
                            record_sig,
                            specs,
                            scope.start,
                            scope.next,
                            pos,
                            sub_sig,
                        ) {
                            errors.push(subrecord_order_error_message(record_sig, sub_sig));
                            bound.push(None);
                            active_scope = Some(ActiveScope {
                                poisoned: true,
                                ..scope
                            });
                            continue;
                        }
                        active_scope = Some(ActiveScope {
                            next: pos + 1,
                            ..scope
                        });
                        bound.push(Some(pos));
                        continue;
                    }

                    if scope.anchor_count > 1
                        && is_qust_alias_scope(record_sig, specs, scope.start)
                        && qust_reference_alias_batched_child(sub_sig)
                        && specs[scope.start + 1..scope.next]
                            .iter()
                            .any(|s| s.id.as_str() == sub_sig)
                    {
                        active_scope = Some(ActiveScope {
                            batched: true,
                            ..scope
                        });
                        bound.push(
                            (scope.start + 1..scope.next).find(|&i| specs[i].id.as_str() == sub_sig),
                        );
                        continue;
                    }

                    if specs[scope.start..scope.end]
                        .iter()
                        .any(|s| s.id.as_str() == sub_sig)
                    {
                        if !race_body_data_behavior_transition(
                            record_sig,
                            specs,
                            scope.start,
                            scope.end,
                            sub_sig,
                        ) {
                            errors.push(subrecord_order_error_message(record_sig, sub_sig));
                            bound.push(None);
                            active_scope = Some(ActiveScope {
                                poisoned: true,
                                ..scope
                            });
                            continue;
                        }
                    }
                }
            }

            cursor = scope.end;
            active_scope = None;
        }

        // Find from cursor forward (in-sequence match). A signature can appear
        // both as a child inside a scoped block and later as a normal slot
        // (NPC_.FULL, SCEN.PNAM/INAM). A scoped child is only a valid starting
        // match when it is the scope anchor, so keep scanning for a later slot.
        let forward_pos = forward_starting_spec_position(record_sig, specs, cursor, sub_sig);

        if let Some(pos) = forward_pos {
            let spec = &specs[pos];
            if spec.scope_id.is_some() {
                let (start, end) = scope_segment_bounds(record_sig, specs, pos);
                active_scope = Some(ActiveScope {
                    start,
                    end,
                    next: pos + 1,
                    anchor_count: 1,
                    batched: false,
                    poisoned: false,
                    closed: false,
                });
                bound.push(Some(pos));
                continue;
            }
            // A non-repeatable slot moves the cursor past it; a repeatable one keeps it so later same-sig matches stay in order.
            if !spec.repeatable {
                cursor = pos + 1;
            } else {
                cursor = pos;
            }
            bound.push(Some(pos));
            continue;
        }

        errors.push(subrecord_order_error_message(record_sig, sub_sig));
        bound.push(None);
        // The cursor stays put: xEdit treats the bad subrecord as skipped.
    }

    debug_assert_eq!(bound.len(), record.subrecords.len());
    (errors, bound)
}

/// `subrecord_order_walk` honouring the record's `allow_unordered`: xEdit binds
/// each subrecord of an unordered record (REFR, ACHR, CELL) to any member that
/// handles its signature, so only signatures the record does not define are errors.
pub(crate) fn record_subrecord_order_walk(
    record: &ParsedRecord,
    allow_unordered: bool,
    specs: &[SchemaSubrecordJson],
) -> (Vec<String>, Vec<Option<usize>>) {
    let (errors, bound) = subrecord_order_walk(record, specs);
    if !allow_unordered {
        return (errors, bound);
    }
    // Each `None` binding pairs, in order, with one emitted error.
    let mut errors = errors.into_iter();
    let kept = record
        .subrecords
        .iter()
        .zip(&bound)
        .filter(|(_, pos)| pos.is_none())
        .filter_map(|(sub, _)| {
            let error = errors.next()?;
            (!specs.iter().any(|s| s.id.as_str() == sub.signature.as_str())).then_some(error)
        })
        .collect();
    (kept, bound)
}

/// Whether `spec`'s codec can hold `len` bytes; variable or unknown codecs can.
fn spec_fits_payload(spec: &SchemaSubrecordJson, len: usize) -> bool {
    crate::plugin_runtime::authoring::authoring_serialize::codec_accepts_payload_length(spec.codec.as_deref().unwrap_or(""), len)
        != Some(false)
}

/// The spec the order walk bound `sub` to; for an out-of-order subrecord, the first spec of its signature the
/// payload fits, else the first of its signature.
pub(crate) fn bound_or_fitting_spec<'s>(
    specs: &'s [SchemaSubrecordJson],
    bound: Option<usize>,
    sub: &ParsedSubrecord,
) -> Option<&'s SchemaSubrecordJson> {
    let same_sig = |s: &&SchemaSubrecordJson| s.id.as_str() == sub.signature.as_str();
    bound.map(|pos| &specs[pos]).or_else(|| {
        specs.iter().filter(same_sig).find(|s| spec_fits_payload(s, sub.data.len())).or_else(|| specs.iter().find(same_sig))
    })
}

fn forward_starting_spec_position(
    record_sig: &str,
    specs: &[SchemaSubrecordJson],
    cursor: usize,
    sub_sig: &str,
) -> Option<usize> {
    (cursor..specs.len()).find(|&pos| {
        let spec = &specs[pos];
        if spec.id.as_str() != sub_sig {
            return false;
        }
        if spec.scope_id.is_none() {
            return true;
        }
        let (start, _) = scope_segment_bounds(record_sig, specs, pos);
        pos == start
            || spec.arm_start
            || (record_sig == "RACE" && spec.scope_id.as_deref() == Some("subgraph_data")
            && matches!(sub_sig, "SGNM" | "STKD"))
    })
}

fn scope_segment_bounds(
    record_sig: &str,
    specs: &[SchemaSubrecordJson],
    pos: usize,
) -> (usize, usize) {
    if is_qust_alias_scope(record_sig, specs, pos) {
        let mut start = pos;
        while start > 0
            && is_qust_alias_scope(record_sig, specs, start - 1)
            && qust_alias_anchor(specs[start].id.as_str()).is_none()
        {
            start -= 1;
        }

        if qust_alias_anchor(specs[start].id.as_str()).is_some() {
            let mut end = start + 1;
            while end < specs.len()
                && is_qust_alias_scope(record_sig, specs, end)
                && qust_alias_anchor(specs[end].id.as_str()).is_none()
            {
                end += 1;
            }
            return (start, end);
        }
    }

    let scope = specs[pos].scope_id.as_deref();
    let mut start = pos;
    while start > 0 && specs[start - 1].scope_id.as_deref() == scope {
        start -= 1;
    }

    let mut end = pos + 1;
    while end < specs.len() && specs[end].scope_id.as_deref() == scope {
        end += 1;
    }

    (start, end)
}

fn is_qust_alias_scope(record_sig: &str, specs: &[SchemaSubrecordJson], pos: usize) -> bool {
    record_sig == "QUST" && specs[pos].scope_id.as_deref() == Some("aliases")
}

/// Whether `sig` begins a nested repeated element inside a flattened scope. The generated schema keeps a scope id
/// but not the nested array/union boundaries, so only grammars proven to contain such elements are listed.
fn scope_repeating_element_anchor(
    record_sig: &str,
    scope_id: Option<&str>,
    sig: &str,
    specs: &[SchemaSubrecordJson],
    scope_start: usize,
    scope_end: usize,
    next: usize,
) -> bool {
    let position = |target: &str| {
        specs[scope_start..scope_end]
            .iter()
            .position(|spec| spec.id.as_str() == target)
            .map(|offset| scope_start + offset)
    };
    match scope_id {
        Some("subgraph_data") if record_sig == "RACE" => match sig {
            "SGNM" | "STKD" => true,
            "SAPT" => position("SGNM").is_some_and(|anchor| next > anchor)
                && position("SRAF").is_some_and(|end| next <= end),
            _ => false,
        },
        // LAND layers: array of BTXT | (ATXT + VTXT). Both BTXT and ATXT start
        // an element; VTXT is the ATXT alpha-data child.
        Some("layers") => record_sig == "LAND" && matches!(sig, "BTXT" | "ATXT"),
        // Object Template (WEAP/ARMO/...): OBTE count, then a 'Combinations'
        // RArray of [OBTF, FULL, OBTS], then STOP. OBTF starts each combination
        // but is not the scope's first member (OBTE is).
        // Every member of a combination is optional, so OBTS (or FULL) can start one.
        Some("object_template") => matches!(sig, "OBTF" | "FULL" | "OBTS"),
        // One quest stage index contains repeated log entries; each log entry
        // can in turn contain repeated conditions.
        Some("stages") if record_sig == "QUST" => match sig {
            "QSDT" => true,
            "CTDA" => {
                position("QSDT").is_some_and(|qsdt| next > qsdt)
                    && position("CNAM").is_none_or(|cnam| next <= cnam)
            }
            _ => false,
        },
        // One quest objective contains repeated targets; each target can have
        // repeated conditions.
        Some("objectives") if record_sig == "QUST" => match sig {
            "QSTA" => true,
            "CTDA" => position("QSTA").is_some_and(|qsta| next > qsta),
            _ => false,
        },
        // Alias conditions are a nested repeated condition array, but only
        // while the cursor remains in that alias's CTDA/CIS region. Once a
        // later alias field is consumed, CTDA cannot jump backward.
        Some("aliases") if record_sig == "QUST" && sig == "CTDA" => {
            position("CIS2").is_some_and(|cis2| next <= cis2.saturating_add(1))
        }
        // A terminal menu item can carry more than one condition.
        Some("menu_items") => record_sig == "TERM" && sig == "CTDA",
        // A magic effect can carry a conjunction of multiple conditions.
        Some("effects") => matches!(record_sig, "ALCH" | "ENCH" | "SPEL") && sig == "CTDA",
        // DEST owns an array of destruction stages, each beginning at DSTD and
        // ending at DSTF.
        Some("destructible") => sig == "DSTD",
        _ => false,
    }
}

fn race_body_data_behavior_transition(
    record_sig: &str,
    specs: &[SchemaSubrecordJson],
    scope_start: usize,
    scope_end: usize,
    sub_sig: &str,
) -> bool {
    if record_sig != "RACE"
        || specs[scope_start].scope_id.as_deref() != Some("body_data")
        || !matches!(sub_sig, "MNAM" | "FNAM")
    {
        return false;
    }
    let target_scope = if sub_sig == "MNAM" {
        "male_behavior_graph"
    } else {
        "female_behavior_graph"
    };
    forward_starting_spec_position(record_sig, specs, scope_end, sub_sig).is_some_and(|pos| {
        specs[pos].scope_id.as_deref() == Some(target_scope)
            && scope_segment_bounds(record_sig, specs, pos).0 == pos
    })
}

fn qust_nested_condition_missing_parent(
    record_sig: &str,
    scope_id: Option<&str>,
    sub_sig: &str,
    specs: &[SchemaSubrecordJson],
    scope_start: usize,
    scope_end: usize,
    next: usize,
) -> bool {
    if record_sig != "QUST" || sub_sig != "CTDA" {
        return false;
    }
    let position = |target: &str| {
        specs[scope_start..scope_end]
            .iter()
            .position(|spec| spec.id.as_str() == target)
            .map(|offset| scope_start + offset)
    };
    match scope_id {
        Some("stages") => {
            !position("QSDT").is_some_and(|qsdt| next > qsdt)
                || position("CNAM").is_some_and(|cnam| next > cnam)
        }
        Some("objectives") => !position("QSTA").is_some_and(|qsta| next > qsta),
        _ => false,
    }
}

fn race_body_data_forward_jump_crosses_section_anchor(
    record_sig: &str,
    specs: &[SchemaSubrecordJson],
    scope_start: usize,
    next: usize,
    target: usize,
    sub_sig: &str,
) -> bool {
    record_sig == "RACE"
        && specs[scope_start].scope_id.as_deref() == Some("body_data")
        && matches!(sub_sig, "MODL" | "MODT" | "MODC" | "MODS" | "MODF")
        && specs[next..target]
            .iter()
            .any(|spec| matches!(spec.id.as_str(), "FNAM" | "INDX"))
}

fn qust_alias_anchor(sig: &str) -> Option<&'static str> {
    match sig {
        "ALST" => Some("reference"),
        "ALLS" => Some("location"),
        "ALCS" => Some("ref_collection"),
        _ => None,
    }
}

fn qust_alias_scoped_sig(specs: &[SchemaSubrecordJson], sig: &str) -> bool {
    specs
        .iter()
        .any(|s| s.scope_id.as_deref() == Some("aliases") && s.id.as_str() == sig)
}

fn qust_reference_alias_batched_child(sig: &str) -> bool {
    matches!(sig, "ALCO" | "ALCL" | "ALNT" | "ALLA")
}

fn subrecord_order_error_message(record_sig: &str, sub_sig: &str) -> String {
    let card = subrecord_signature_cardinal(sub_sig);
    format!(
        "Error: record {record_sig} contains unexpected (or out of order) subrecord {sub_sig} {card:08X}"
    )
}

/// Read the 4 signature bytes as a little-endian u32.
/// xEdit: `IntToHex(Int64(Cardinal('XILS')), 8)`.
pub(crate) fn subrecord_signature_cardinal(sig: &str) -> u32 {
    let bytes = sig.as_bytes();
    let mut buf = [0u8; 4];
    for (i, b) in bytes.iter().take(4).enumerate() {
        buf[i] = *b;
    }
    u32::from_le_bytes(buf)
}

/// Some(N) with N > 0 if the payload is longer than the schema codec declares; None for variable-length codecs or
/// an exact size. Mirrors `refs/xedit/Core/wbImplementation.pas:15614`.
pub(crate) fn subrecord_unused_byte_count(
    sub: &ParsedSubrecord,
    spec: &SchemaSubrecordJson,
) -> Option<usize> {
    let codec = spec.codec.as_deref()?;
    let declared = codec_declared_size(codec)?;
    // A trailing variable member (FMRS 'Unknown' bytes, LCEC cell array, VMAD
    // scripts) is kept as a field with no codec token: the data runs past the codec.
    if let Some(tokens) = codec.strip_prefix("struct:") {
        let token_count = tokens.split([',', ' ']).filter(|t| !t.trim().is_empty()).count();
        if spec.fields.iter().filter(|f| f.kind != "empty").count() > token_count {
            return None;
        }
    }
    let actual = sub.data.len();
    if actual > declared {
        Some(actual - declared)
    } else {
        None
    }
}

pub(crate) struct MemberIssue {
    pub severity: &'static str,
    pub category: &'static str,
    pub message: String,
}

/// Unknown flags, unknown enums and short data for every struct member of a subrecord, via the shared keystone
/// `struct_field_layout_versioned` so detection covers the same fields conv-flags masks and conv-refs FK-validates.
/// `form_version` selects the active union variant.
///
/// Flag members give an unknown-bit list (`TwbFlagsDef.Check`, comma-joined); scalar enums give an unknown value
/// (`TwbEnumDef.ToString`, `<Unknown: N $H>`). A member whose `offset+width` exceeds the payload is short, reported
/// as xEdit's "Expected {width} bytes of data, found {available}". That is xEdit's per-member check (SNDR.BNAM
/// "Static Attenuation" u16, RACE.HCLF member); a whole-subrecord codec-size check false-positives on
/// PACK.CNAM/FURN.WBDT.
pub(crate) fn struct_member_errors(
    record_sig: &str,
    sub: &ParsedSubrecord,
    spec: Option<&SchemaSubrecordJson>,
    bound: bool,
    form_version: Option<u16>,
    schema: &CompiledSchema,
) -> Vec<MemberIssue> {
    let spec = spec.or_else(|| {
        schema
            .records
            .get(record_sig)?
            .subrecords
            .iter()
            .find(|s| s.id.as_str() == sub.signature.as_str())
    });
    let Some(spec) = spec else {
        return Vec::new();
    };
    // Arms of one size picked by an earlier subrecord (AECH.DNAM by KNAM) can't be told
    // apart by the payload alone; checking the first one misreads the others.
    let ambiguous_arms = spec.union_selector.as_deref() != Some("record_form_version")
        && spec
            .union_variants
            .iter()
            .filter(|v| crate::validate_refs::codec_width(v.codec.as_deref().unwrap_or("")) == Some(sub.data.len()))
            .count()
            > 1;
    if ambiguous_arms {
        return Vec::new();
    }
    let mut layout = CompiledSchema::struct_field_layout_for_data(spec, form_version, sub.data.len());
    // A struct with a trailing token-less member (REFR.XLOC's `bytes` tail) has no keystone
    // layout; its leading members still sit at fixed offsets.
    if layout.is_empty()
        && spec.union_variants.is_empty()
        && let Some(tokens) = spec.codec.as_deref().and_then(|c| c.strip_prefix("struct:"))
    {
        let token_count = tokens.split(',').filter(|t| !t.trim().is_empty()).count();
        if spec.fields.iter().all(|f| f.array.is_none()) && spec.fields.len() > token_count {
            layout = crate::plugin_runtime::struct_field_layout_for(
                &spec.id,
                spec.codec.as_deref(),
                &spec.fields[..token_count],
                form_version,
            );
        }
    }
    let mut out = Vec::new();
    let data = sub.data.as_ref();
    for member in &layout {
        if member.width == 0 {
            continue;
        }
        let available = data.len().saturating_sub(member.offset);
        // xEdit `aOptionalFromElement`: trailing members past the required
        // prefix may be absent altogether (NPC_.TEND holds just its Value byte).
        if available == 0 && spec.min_size.is_some_and(|min| member.offset >= min) {
            continue;
        }
        // Member runs past the payload. xEdit only size-checks fixed numeric members, and the layout width is that fixed
        // size (FO76 truncation cases: BNAM, HCLF member).
        if available < member.width {
            out.push(MemberIssue {
                severity: "error",
                category: "data_size",
                message: format!(
                    "Expected {} bytes of data, found {}",
                    member.width, available
                ),
            });
            continue;
        }
        let Some(eref) = member.enum_ref else {
            continue;
        };
        if schema.enums.get(eref).is_none() {
            continue;
        }
        let Some(value) = read_enum_value(&data[member.offset..], member.width) else {
            continue;
        };
        // The layout is resolved by subrecord SIG and is scope-blind: a scope-overloaded subrecord (QUST.FNAM: objective
        // flags under scope_id "objectives", a 25-bit alias flag set under "aliases") arrives bound to whichever spec came
        // first. This check is warn-only and must never flag a legitimate value, so accept anything valid under any scope's
        // enum for this path. A masking consumer needs the real scope (see `enum_ref_at_in_scope`).
        let defs: Vec<&crate::plugin_runtime::SchemaEnumJson> = if bound {
            Vec::new()
        } else {
            schema
                .enum_refs_at_all_scopes(record_sig, &member.field_path)
                .into_iter()
                .filter_map(|r| schema.enums.get(r))
                .collect()
        };
        let defs = if defs.is_empty() {
            match schema.enums.get(eref) {
                Some(d) => vec![d],
                None => continue,
            }
        } else {
            defs
        };
        if defs.iter().all(|d| d.is_flags()) {
            if defs.iter().any(|d| d.unknown_is_unused) {
                continue;
            }
            let known = defs.iter().fold(0u128, |acc, d| acc | known_flag_bits(d));
            let bit_count = (member.width * 8).min(128);
            if let Some(msg) = unknown_bits_message((value as u128) & !known, bit_count) {
                out.push(MemberIssue {
                    severity: "error",
                    category: "unknown_flag",
                    message: msg,
                });
            }
        } else {
            let shift = 128 - member.width * 8;
            let value = if member.signed { (value << shift) >> shift } else { value };
            if defs.iter().all(|d| d.token_for_value(value).is_none() || !is_named(d, value)) {
                out.push(MemberIssue {
                    severity: "error",
                    category: "unknown_enum",
                    message: unknown_int_string(value),
                });
            }
        }
    }
    out
}

/// xEdit `TwbFlagsDef.Check` over the 32-bit record-header flags: the comma-joined `<Unknown: bit $H>` list for set
/// bits not valid under this record's `record_flags` metadata. None when all bits are valid, the def is permissive or
/// no metadata was captured (header bits we didn't model are never flagged).
pub(crate) fn record_flag_error(
    record: &ParsedRecord,
    spec: &crate::plugin_runtime::SchemaRecordJson,
) -> Option<String> {
    let rf = spec.record_flags()?;
    let invalid = rf.invalid_bits(record.flags);
    unknown_bits_message(invalid as u128, 32)
}

/// Render set bits of `bits` (scanning 0..bit_count) as xEdit's comma-joined
/// `<Unknown: i $H>` list. None when no bits are set.
fn unknown_bits_message(bits: u128, bit_count: usize) -> Option<String> {
    let mut parts = Vec::new();
    for bit in 0..bit_count.min(128) {
        if (bits >> bit) & 1 == 1 {
            parts.push(unknown_int_string(bit as i128));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

/// OR of the bit positions named by a flags enum. Each `values` entry is the bit's mask (`0x400` is bit 10), so a
/// single-bit value adds that bit and a composite entry adds all its set bits.
fn known_flag_bits(enum_def: &SchemaEnumJson) -> u128 {
    let mut mask: u128 = 0;
    for entry in &enum_def.values {
        if entry.value > 0 && is_named(enum_def, entry.value) {
            mask |= entry.value as u128;
        }
    }
    mask
}

/// xEdit prints an entry with an empty name (`wbFlags(['', '', 'Leveled Lock'])`) as
/// `<Unknown: N>`, so a placeholder entry does not make its value known.
fn is_named(enum_def: &SchemaEnumJson, value: i128) -> bool {
    enum_def.label_for_value(value) != Some("")
}

fn read_enum_value(data: &[u8], byte_width: usize) -> Option<i128> {
    if byte_width == 0 || data.len() < byte_width || byte_width > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    buf[..byte_width].copy_from_slice(&data[..byte_width]);
    Some(u64::from_le_bytes(buf) as i128)
}

/// xEdit `wbGetUnknownIntString` (`wbInterface.pas:23990`): `<Unknown: {decimal} ${hex}>`, uppercase hex with leading
/// zeros trimmed. The 8-digit signature suffix only applies to full-cardinal values, so it is omitted.
fn unknown_int_string(value: i128) -> String {
    if value == 0 {
        // IntToHex(0).TrimLeft(['0']) == "" ⇒ no $hex segment.
        return "<Unknown: 0>".to_string();
    }
    format!("<Unknown: {value} ${:X}>", value)
}

fn codec_declared_size(codec: &str) -> Option<usize> {
    match codec {
        "u8" | "i8" | "int8" | "uint8" => Some(1),
        "u16" | "i16" | "int16" | "uint16" => Some(2),
        "u32" | "i32" | "int32" | "uint32" | "f32" | "float" | "float32" | "formid" | "form_id" => {
            Some(4)
        }
        "u64" | "i64" | "int64" | "uint64" | "f64" | "double" => Some(8),
        "empty" => Some(0),
        "zstring" | "lstring" | "bytes" | "raw" | "string" | "lenstring16" | "omod_data"
        | "model_info" | "formid_array" => None,
        other => {
            if let Some(rest) = other.strip_prefix("struct:") {
                struct_codec_size(rest)
            } else if other.starts_with("array:") || other.starts_with("array_struct:") {
                None
            } else if let Some(rest) = other.strip_prefix("fixed_string:") {
                rest.parse::<usize>().ok()
            } else {
                None
            }
        }
    }
}

/// Byte size of a comma- or space-separated struct codec ("I,I,f" and "I I f" are both 12).
fn struct_codec_size(spec: &str) -> Option<usize> {
    let mut total: usize = 0;
    for tok in spec.split(|c| c == ',' || c == ' ') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let size = match tok {
            "b" | "B" | "?" => 1,
            "h" | "H" => 2,
            "i" | "I" | "f" | "l" | "L" => 4,
            "q" | "Q" | "d" => 8,
            // s260: fixed 260-byte string fields used in some schemas
            "s260" => 260,
            _ => return None,
        };
        total += size;
    }
    Some(total)
}

/// Test-only walker wrapper that ignores the rich context for simpler assertions.
#[cfg(test)]
pub(crate) fn walk_plugin_for_test<F>(
    plugin: &ParsedPlugin,
    plugin_load_index: usize,
    visitor: &mut F,
) where
    F: FnMut(&PathBuilder, VisitedKind),
{
    let mut inner = |path: &PathBuilder, kind: VisitedKind, _ctx: WalkContext<'_>| {
        visitor(path, kind);
    };
    walk_plugin(plugin, plugin_load_index, &mut inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_runtime::{
        ParsedGroup, ParsedPlugin, ParsedPluginHeader, ParsedRecord, ParsedSubrecord,
        SchemaRecordFlagsJson, SchemaRecordJson,
    };
    use bytes::Bytes;
    use smol_str::SmolStr;

    fn empty_subrec(sig: &str) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(sig),
            data: Bytes::new(),
            semantic_type: None,
        }
    }

    fn edid_subrec(name: &str) -> ParsedSubrecord {
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        ParsedSubrecord {
            signature: SmolStr::new("EDID"),
            data: Bytes::from(bytes),
            semantic_type: Some("zstring".to_string()),
        }
    }

    fn record(sig: &str, form_id: u32, edid: Option<&str>) -> ParsedRecord {
        let mut subs = Vec::new();
        if let Some(e) = edid {
            subs.push(edid_subrec(e));
        }
        ParsedRecord {
            signature: SmolStr::new(sig),
            form_id,
            flags: 0,
            version_control: 0,
            form_version: None,
            version2: None,
            subrecords: subs,
            raw_payload: None,
            parse_error: None,
        }
    }

    #[test]
    fn walker_visits_records() {
        {
            let plugin = ParsedPlugin {
                plugin_name: "p.esp".to_string(),
                file_path: String::new(),
                header_size: 0,
                header: ParsedPluginHeader::default_for_test(),
                root_items: vec![ParsedItem::Record(record(
                    "GMST",
                    0x0000_0001,
                    Some("MyGMST"),
                ))],
                game: None,
            };
            let mut visited = Vec::new();
            let mut collector = |path: &PathBuilder, kind: VisitedKind| {
                visited.push((path.render(), kind));
            };
            walk_plugin_for_test(&plugin, 1, &mut collector);
            assert_eq!(visited.len(), 2);
            assert_eq!(visited[0].1, VisitedKind::Record);
            assert!(visited[0].0.contains("[GMST:00000001]"));

        }
        {
            let wrld_record = record("WRLD", 0x0125_DA15, Some("APPALACHIA"));
            let cell_record = record("CELL", 0x0126_28FE, Some("OriginExt"));
            let refr_record = record("REFR", 0x0131_B717, None);

            let cell_children = ParsedItem::Group(ParsedGroup {
                label: 0x0126_28FE_u32.to_le_bytes(),
                group_type: 6,
                tail: Bytes::new(),
                children: vec![ParsedItem::Record(refr_record)],
            });
            let world_children = ParsedItem::Group(ParsedGroup {
                label: 0x0125_DA15_u32.to_le_bytes(),
                group_type: 1,
                tail: Bytes::new(),
                children: vec![ParsedItem::Record(cell_record), cell_children],
            });
            let top_wrld = ParsedItem::Group(ParsedGroup {
                label: *b"WRLD",
                group_type: 0,
                tail: Bytes::new(),
                children: vec![ParsedItem::Record(wrld_record), world_children],
            });
            let plugin = ParsedPlugin {
                plugin_name: "p.esp".to_string(),
                file_path: String::new(),
                header_size: 0,
                header: ParsedPluginHeader::default_for_test(),
                root_items: vec![top_wrld],
                game: None,
            };

            let mut record_paths: Vec<(String, String)> = Vec::new();
            let mut collector = |path: &PathBuilder, kind: VisitedKind| {
                if kind == VisitedKind::Record {
                    record_paths.push((
                        path.render(),
                        path.components.last().cloned().unwrap_or_default(),
                    ));
                }
            };
            walk_plugin_for_test(&plugin, 1, &mut collector);

            let sigs: Vec<&str> = record_paths
                .iter()
                .map(|(_, last)| {
                    if last.contains("[WRLD") {
                        "WRLD"
                    } else if last.contains("[CELL") {
                        "CELL"
                    } else if last.contains("[REFR") {
                        "REFR"
                    } else {
                        "?"
                    }
                })
                .collect();
            assert_eq!(sigs, vec!["WRLD", "CELL", "REFR"]);

            let refr_path = &record_paths[2].0;
            assert!(
                refr_path.contains("GRUP World Children of APPALACHIA [WRLD:0125DA15]"),
                "got: {refr_path}"
            );
            assert!(
                refr_path.contains("GRUP Cell Children of OriginExt [CELL:012628FE]"),
                "got: {refr_path}"
            );

        }
    }

    fn make_subrec_spec(id: &str, repeatable: bool) -> SchemaSubrecordJson {
        SchemaSubrecordJson {
            id: id.to_string(),
            kind: "raw".to_string(),
            repeatable,
            ..Default::default()
        }
    }

    fn make_scoped_subrec_spec(id: &str, scope_id: &str) -> SchemaSubrecordJson {
        let mut spec = make_subrec_spec(id, true);
        spec.scope_id = Some(scope_id.to_string());
        spec
    }

    fn spec_with_codec(id: &str, codec: &str) -> SchemaSubrecordJson {
        let mut s = make_subrec_spec(id, false);
        s.codec = Some(codec.to_string());
        s
    }

    #[test]
    fn order_check_generic() {
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_subrec_spec("OBND", false),
                make_subrec_spec("FULL", false),
            ];
            let mut rec = record("ARMO", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("OBND"));
            rec.subrecords.push(empty_subrec("FULL"));
            let errors = subrecord_order_errors(&rec, &specs);
            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_subrec_spec("OBND", false),
            ];
            let mut rec = record("CELL", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("XILS"));
            let errors = subrecord_order_errors(&rec, &specs);
            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0],
                "Error: record CELL contains unexpected (or out of order) subrecord XILS 534C4958"
            );

        }
        {
            // LAND 'layers' is a repeating union: per quadrant a BTXT base plus N ATXT+VTXT alpha layers. The schema lists each
            // once under scope_id "layers"; the walker must accept the repeats.
            let specs = vec![
                make_subrec_spec("DATA", false),
                make_subrec_spec("VNML", false),
                make_subrec_spec("VHGT", false),
                make_scoped_subrec_spec("BTXT", "layers"),
                make_scoped_subrec_spec("ATXT", "layers"),
                make_scoped_subrec_spec("VTXT", "layers"),
                make_subrec_spec("MPCD", true),
            ];
            let mut rec = record("LAND", 0x0001_2345, None);
            for sig in ["DATA", "VNML", "VHGT"] {
                rec.subrecords.push(empty_subrec(sig));
            }
            for _quadrant in 0..2 {
                rec.subrecords.push(empty_subrec("BTXT"));
                for _layer in 0..3 {
                    rec.subrecords.push(empty_subrec("ATXT"));
                    rec.subrecords.push(empty_subrec("VTXT"));
                }
            }
            let errors = subrecord_order_errors(&rec, &specs);
            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_subrec_spec("OBND", false),
                make_subrec_spec("FULL", false),
            ];
            let mut rec = record("ARMO", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("FULL"));
            rec.subrecords.push(empty_subrec("OBND")); // out of order
            let errors = subrecord_order_errors(&rec, &specs);
            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0],
                "Error: record ARMO contains unexpected (or out of order) subrecord OBND 444E424F"
            );

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_subrec_spec("LVLO", true),
                make_subrec_spec("LLCT", false),
            ];
            let mut rec = record("LVLI", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("LVLO"));
            rec.subrecords.push(empty_subrec("LVLO"));
            rec.subrecords.push(empty_subrec("LVLO"));
            rec.subrecords.push(empty_subrec("LLCT"));
            let errors = subrecord_order_errors(&rec, &specs);
            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_scoped_subrec_spec("EFID", "effects"),
                make_scoped_subrec_spec("EFIT", "effects"),
            ];
            let mut rec = record("SPEL", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("EFID"));
            rec.subrecords.push(empty_subrec("EFIT"));
            rec.subrecords.push(empty_subrec("EFID"));
            rec.subrecords.push(empty_subrec("EFIT"));

            let errors = subrecord_order_errors(&rec, &specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_scoped_subrec_spec("EFID", "effects"),
                make_scoped_subrec_spec("EFIT", "effects"),
            ];
            let mut rec = record("SPEL", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("EFID"));
            rec.subrecords.push(empty_subrec("EFID"));
            rec.subrecords.push(empty_subrec("EFIT"));
            rec.subrecords.push(empty_subrec("EFIT"));

            let errors = subrecord_order_errors(&rec, &specs);

            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0],
                "Error: record SPEL contains unexpected (or out of order) subrecord EFIT 54494645"
            );

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_scoped_subrec_spec("INDX", "stages"),
                make_scoped_subrec_spec("QSDT", "stages"),
            ];
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("QSDT"));

            let errors = subrecord_order_errors(&rec, &specs);

            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0],
                "Error: record QUST contains unexpected (or out of order) subrecord QSDT 54445351"
            );

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_subrec_spec("AIDT", false),
                make_scoped_subrec_spec("OBTE", "object_template"),
                make_scoped_subrec_spec("FULL", "object_template"),
                make_subrec_spec("CNAM", false),
                make_subrec_spec("FULL", false),
                make_subrec_spec("DATA", false),
            ];
            let mut rec = record("NPC_", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("AIDT"));
            rec.subrecords.push(empty_subrec("FULL"));
            rec.subrecords.push(empty_subrec("DATA"));

            let errors = subrecord_order_errors(&rec, &specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let specs = vec![
                make_scoped_subrec_spec("ANCH", "rows"),
                make_scoped_subrec_spec("DUPL", "rows"),
                make_scoped_subrec_spec("TAIL", "rows"),
                make_subrec_spec("DUPL", false),
            ];
            let mut rec = record("TEST", 0x0001_2345, None);
            for sig in ["ANCH", "DUPL", "DUPL"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, &specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record TEST contains unexpected (or out of order) subrecord DUPL 4C505544"
                        .to_string()
                ]
            );

        }
    }

    #[test]
    fn order_check_repeated_blocks() {
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");

            for record_sig in ["ALCH", "ENCH", "SPEL"] {
                let specs = &schema
                    .records
                    .get(record_sig)
                    .expect("fo4 schema must contain magic record")
                    .subrecords;
                let mut rec = record(record_sig, 0x001F_2D3E, Some("test"));
                for sig in [
                    "EFID", "EFIT", "CTDA", "CIS1", "CIS2", "CTDA", "CIS1", "CTDA", "CIS2", "EFID",
                    "EFIT", "CTDA",
                ] {
                    rec.subrecords.push(empty_subrec(sig));
                }

                let errors = subrecord_order_errors(&rec, specs);

                assert!(errors.is_empty(), "{record_sig}: {errors:?}");
            }

        }
        {
            let specs = vec![
                make_subrec_spec("EDID", false),
                make_scoped_subrec_spec("OBTE", "object_template"),
                make_scoped_subrec_spec("OBTF", "object_template"),
                make_scoped_subrec_spec("FULL", "object_template"),
                make_scoped_subrec_spec("OBTS", "object_template"),
                make_scoped_subrec_spec("STOP", "object_template"),
            ];
            let mut rec = record("WEAP", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("OBTE"));
            for _combination in 0..2 {
                rec.subrecords.push(empty_subrec("OBTF"));
                rec.subrecords.push(empty_subrec("FULL"));
                rec.subrecords.push(empty_subrec("OBTS"));
            }
            rec.subrecords.push(empty_subrec("STOP"));
            let errors = subrecord_order_errors(&rec, &specs);
            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema.records.get("WRLD").expect("fo4 schema must contain WRLD").subrecords;
            let mut rec = record("WRLD", 0x0000_003C, Some("Commonwealth"));
            for len in [4, 16] {
                rec.subrecords.push(ParsedSubrecord {
                    signature: SmolStr::new("WLEV"),
                    data: Bytes::from(vec![0u8; len]),
                    semantic_type: None,
                });
            }
            let (errors, bound) = subrecord_order_walk(&rec, specs);
            assert!(errors.is_empty(), "got: {errors:?}");
            let labels: Vec<_> = bound
                .iter()
                .skip(1)
                .map(|pos| pos.and_then(|p| specs[p].display_label.as_deref()))
                .collect();
            assert_eq!(labels, [Some("Dimension"), Some("Cell Data")]);
            let cell_data = &specs[bound[2].unwrap()];
            assert_eq!(subrecord_unused_byte_count(&rec.subrecords[2], cell_data), None);
        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("TERM")
                .expect("fo4 schema must contain TERM")
                .subrecords;
            let mut rec = record("TERM", 0x0716_6B54, Some("HVRamosTerminal"));

            for sig in [
                "OBND", "FULL", "MODL", "SNAM", "ITXT", "RNAM", "ANAM", "CTDA", "CTDA", "ITXT", "RNAM",
                "ANAM", "CTDA",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("ACTI")
                .expect("fo4 schema must contain ACTI")
                .subrecords;
            let mut rec = record("ACTI", 0x0714_B67F, Some("VHDLegionOliverGenerator01"));

            for sig in [
                "OBND", "FULL", "MODL", "DEST", "DSTD", "DSTF", "DSTD", "DSTF", "DSTD", "DMDL", "DSTF",
                "DSTD", "DSTF",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("ACTI")
                .expect("fo4 schema must contain ACTI")
                .subrecords;
            let mut rec = record("ACTI", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("DSTD"));

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record ACTI contains unexpected (or out of order) subrecord DSTD 44545344"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("RACE")
                .expect("fo4 schema must contain RACE")
                .subrecords;
            let mut rec = record("RACE", 0x0709_87DF, Some("CaucasianOldAged"));

            for sig in [
                "FULL", "DESC", "MNAM", "MODT", "FNAM", "MODT", "VTCK", "PNAM", "UNAM", "NAM1", "MNAM",
                "INDX", "MODL", "MODT", "FNAM", "INDX", "MODL", "MODT", "MNAM", "MODL", "MODT", "FNAM",
                "MODL", "MODT", "CNAM",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("RACE")
                .expect("fo4 schema must contain RACE")
                .subrecords;
            let mut rec = record("RACE", 0x0001_2345, Some("test"));
            for sig in ["NAM1", "MNAM", "INDX", "MODL", "MODL"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record RACE contains unexpected (or out of order) subrecord MODL 4C444F4D"
                        .to_string()
                ]
            );

        }
    }

    #[test]
    fn order_check_qust() {
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0715_72E8, Some("vDialogueEDE"));

            for sig in [
                "FULL", "CTDA", "CTDA", "INDX", "QSDT", "CTDA", "CTDA", "CNAM", "QSDT", "CTDA", "CNAM",
                "QOBJ", "NNAM", "QSTA", "QSTA", "QOBJ", "NNAM", "QSTA",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            for sig in ["INDX", "CTDA"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record QUST contains unexpected (or out of order) subrecord CTDA 41445443"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            for sig in ["QOBJ", "CTDA"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record QUST contains unexpected (or out of order) subrecord CTDA 41445443"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            rec.subrecords.push(empty_subrec("QSTA"));

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record QUST contains unexpected (or out of order) subrecord QSTA 41545351"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            for sig in ["INDX", "QSDT", "CNAM", "CTDA"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record QUST contains unexpected (or out of order) subrecord CTDA 41445443"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0700_8E69, Some("RE_ObjectKMK01"));

            for sig in ["VMAD", "FULL", "ENAM", "FLTR", "NEXT", "ANAM"] {
                rec.subrecords.push(empty_subrec(sig));
            }
            for _ in 0..6 {
                rec.subrecords.push(empty_subrec("ALST"));
            }
            for _ in 0..4 {
                rec.subrecords.push(empty_subrec("ALCO"));
            }
            for _ in 0..4 {
                rec.subrecords.push(empty_subrec("ALCL"));
            }
            for _ in 0..4 {
                rec.subrecords.push(empty_subrec("ALNT"));
            }
            for _ in 0..4 {
                rec.subrecords.push(empty_subrec("ALLA"));
            }
            for _ in 0..2 {
                rec.subrecords.push(empty_subrec("ALDN"));
            }
            rec.subrecords.push(empty_subrec("ALPC"));
            for _ in 0..3 {
                rec.subrecords.push(empty_subrec("VTCK"));
            }
            rec.subrecords.push(empty_subrec("ALCS"));
            rec.subrecords.push(empty_subrec("ALMI"));

            let errors = subrecord_order_errors(&rec, specs);

            let expected = vec![
                "Error: record QUST contains unexpected (or out of order) subrecord ALDN 4E444C41"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord ALDN 4E444C41"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord ALPC 43504C41"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord VTCK 4B435456"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord VTCK 4B435456"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord VTCK 4B435456"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord ALCS 53434C41"
                    .to_string(),
                "Error: record QUST contains unexpected (or out of order) subrecord ALMI 494D4C41"
                    .to_string(),
            ];
            assert_eq!(errors, expected);

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));

            for sig in ["ALST", "ALST", "ALCO", "ALCO", "ALST", "ALDN"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));

            for sig in [
                "ALST", "CTDA", "CIS1", "CIS2", "CTDA", "CIS1", "CIS2", "ALDN",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));

            for sig in ["ALST", "CTDA", "ALDN", "CTDA"] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert_eq!(
                errors,
                vec![
                    "Error: record QUST contains unexpected (or out of order) subrecord CTDA 41445443"
                        .to_string()
                ]
            );

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4")
                .expect("fo4 schema must compile");
            let specs = &schema
                .records
                .get("QUST")
                .expect("fo4 schema must contain QUST")
                .subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));

            for sig in [
                "ALST", "ALST", "ALCO", "ALCO", "ALLS", "ALID", "ALCS", "ALMI",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }

            let errors = subrecord_order_errors(&rec, specs);

            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4").unwrap();
            let specs = &schema.records.get("QUST").unwrap().subrecords;
            let mut rec = record("QUST", 0x0001_2345, Some("test"));
            for sig in [
                "ALST", "ALID", "FNAM", "ALFR", "ALED",
                "ALLS", "ALID", "FNAM", "ALFL", "ALED",
                "ALST", "ALID", "FNAM", "ALFA", "ALRT", "ALED",
                "ALLS", "ALID", "FNAM", "ALFL", "ALED",
                "ALST", "ALID", "FNAM", "ALFA", "ALRT", "ALED",
            ] {
                rec.subrecords.push(empty_subrec(sig));
            }
            let errors = subrecord_order_errors(&rec, specs);
            assert!(errors.is_empty(), "got: {errors:?}");

        }
        {
            let schema = crate::plugin_runtime::compiled_schema_for_game("fo4").unwrap();
            let specs = &schema.records.get("QUST").unwrap().subrecords;
            let mut tail = record("QUST", 0x0001_2345, Some("test"));
            for sig in [
                "ALST", "ALID", "FNAM", "ALED", "ALCS", "ALMI",
                "ALST", "ALID", "FNAM", "ALFE", "ALFD", "ALDI", "ALED",
            ] {
                tail.subrecords.push(empty_subrec(sig));
            }
            let errors = subrecord_order_errors(&tail, specs);
            assert!(errors.is_empty(), "got: {errors:?}");

            let mut bad = record("QUST", 0x0001_2345, Some("test"));
            for sig in ["ALST", "ALID", "ALST", "FNAM", "ALED", "ALID", "ALID"] {
                bad.subrecords.push(empty_subrec(sig));
            }
            assert!(!subrecord_order_errors(&bad, specs).is_empty());
        }
    }

    fn fake_schema_for_cell() -> CompiledSchema {
        use crate::plugin_runtime::SchemaRecordJson;
        use std::collections::HashMap;

        let mut records = HashMap::new();
        records.insert(
            "CELL".to_string(),
            SchemaRecordJson {
                id: "CELL".to_string(),
                subrecords: vec![
                    make_subrec_spec("EDID", false),
                    make_subrec_spec("FULL", false),
                    make_subrec_spec("DATA", false),
                ],
                ..Default::default()
            },
        );
        records.insert(
            "REFR".to_string(),
            SchemaRecordJson {
                id: "REFR".to_string(),
                subrecords: vec![
                    make_subrec_spec("EDID", false),
                    make_subrec_spec("NAME", false),
                    spec_with_codec("XPDD", "f32"), // 4-byte declared
                ],
                ..Default::default()
            },
        );
        CompiledSchema {
            records,
            enums: HashMap::new(),
        }
    }

    #[test]
    fn walk_and_check_fires_expected_errors() {
        {
            let mut cell = record("CELL", 0x0126_28FE, Some("OriginExt"));
            cell.subrecords.push(empty_subrec("XILS"));

            let plugin = ParsedPlugin {
                plugin_name: "p.esp".to_string(),
                file_path: String::new(),
                header_size: 0,
                header: ParsedPluginHeader::default_for_test(),
                root_items: vec![ParsedItem::Group(ParsedGroup {
                    label: *b"CELL",
                    group_type: 0,
                    tail: Bytes::new(),
                    children: vec![ParsedItem::Record(cell)],
                })],
                game: None,
            };
            let schema = fake_schema_for_cell();
            let messages = walk_and_check_for_test(&plugin, 1, &schema);
            assert!(
                messages.iter().any(|m| m == "Error: record CELL contains unexpected (or out of order) subrecord XILS 534C4958"),
                "got messages: {messages:?}"
            );

        }
        {
            let mut refr = record("REFR", 0x0131_B717, None);
            refr.subrecords.push(empty_subrec("EDID"));
            refr.subrecords.push(empty_subrec("NAME"));
            refr.subrecords.push(ParsedSubrecord {
                signature: SmolStr::new("XPDD"),
                data: Bytes::from(vec![0u8; 8]), // 4 declared + 4 trailing
                semantic_type: None,
            });

            let plugin = ParsedPlugin {
                plugin_name: "p.esp".to_string(),
                file_path: String::new(),
                header_size: 0,
                header: ParsedPluginHeader::default_for_test(),
                root_items: vec![ParsedItem::Group(ParsedGroup {
                    label: *b"REFR",
                    group_type: 0,
                    tail: Bytes::new(),
                    children: vec![ParsedItem::Record(refr)],
                })],
                game: None,
            };
            let schema = fake_schema_for_cell();
            let messages = walk_and_check_for_test(&plugin, 1, &schema);
            let xpdd_warning = messages
                .iter()
                .find(|m| m.contains("Unused data in") && m.contains("XPDD"));
            assert!(xpdd_warning.is_some(), "got: {messages:?}");
            let msg = xpdd_warning.unwrap();
            assert!(msg.starts_with("<Warning: Unused data in:"));
            assert!(msg.ends_with(">"));
            assert!(msg.contains("[REFR:0131B717]"));
            assert!(msg.contains("XPDD"));

        }
        {
            let mut tnam_spec = enum_subrec_spec("TNAM", "uint32", "keyword_type_enum");
            tnam_spec.display_label = Some("Type".to_string());
            let schema = schema_with_record_and_enum(
                "KYWD",
                vec![make_subrec_spec("EDID", false), tnam_spec],
                keyword_type_enum_0_18(),
            );

            let mut kywd = record("KYWD", 0x078B_0962, Some("Scrap_Ball_PTS"));
            kywd.subrecords
                .push(subrec_with_data("TNAM", 24u32.to_le_bytes().to_vec()));

            let plugin = ParsedPlugin {
                plugin_name: "p.esp".to_string(),
                file_path: String::new(),
                header_size: 0,
                header: ParsedPluginHeader::default_for_test(),
                root_items: vec![ParsedItem::Group(ParsedGroup {
                    label: *b"KYWD",
                    group_type: 0,
                    tail: Bytes::new(),
                    children: vec![ParsedItem::Record(kywd)],
                })],
                game: None,
            };
            let messages = walk_and_check_for_test(&plugin, 1, &schema);
            assert!(
                messages.iter().any(|m| m == "<Unknown: 24 $18>"),
                "got: {messages:?}"
            );

        }
    }

    use crate::plugin_runtime::{SchemaEnumJson, SchemaEnumValueJson, SchemaFieldJson};
    use std::collections::HashMap;

    fn enum_value(value: i128, id: &str) -> SchemaEnumValueJson {
        SchemaEnumValueJson {
            value,
            id: id.to_string(),
        }
    }

    fn make_enum(
        id: &str,
        storage_kind: &str,
        byte_width: usize,
        values: Vec<SchemaEnumValueJson>,
    ) -> SchemaEnumJson {
        SchemaEnumJson {
            id: id.to_string(),
            values,
            storage_kind: storage_kind.to_string(),
            byte_width,
            ..Default::default()
        }
    }

    #[test]
    fn unnamed_enum_entries_are_unknown() {
        // REFR.XLOC flags: wbFlags(['', '', 'Leveled Lock']), so bits 0 and 1 are unknown.
        let mut flags = make_enum("x", "flags", 1, vec![enum_value(1, "value"), enum_value(2, "value"), enum_value(4, "leveled_lock")]);
        flags.labels = [(1, ""), (2, ""), (4, "Leveled Lock")]
            .into_iter()
            .map(|(value, label)| crate::plugin_runtime::SchemaEnumLabelJson { value, label: label.to_string() })
            .collect();
        assert_eq!(known_flag_bits(&flags), 4);
        assert_eq!(unknown_bits_message(1 & !known_flag_bits(&flags), 8).as_deref(), Some("<Unknown: 0>"));
        assert!(!is_named(&flags, 2));
        assert!(is_named(&flags, 4));
    }

    fn enum_subrec_spec(id: &str, codec: &str, enum_ref: &str) -> SchemaSubrecordJson {
        // Real subrecord-level enums (KYWD.TNAM etc.) carry a scalar codec and a single field holding the enum_ref, which
        // struct_field_layout lays out and struct_member_errors reads.
        let mut s = spec_with_codec(id, codec);
        s.enum_ref = Some(enum_ref.to_string());
        s.fields = vec![enum_field("value", codec, Some(enum_ref))];
        s
    }

    fn subrec_with_data(sig: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(sig),
            data: Bytes::from(data),
            semantic_type: None,
        }
    }

    fn enum_field(id: &str, kind: &str, enum_ref: Option<&str>) -> SchemaFieldJson {
        SchemaFieldJson {
            id: id.to_string(),
            kind: kind.to_string(),
            enum_ref: enum_ref.map(str::to_string),
            ..Default::default()
        }
    }

    /// A CompiledSchema with one record and one subrecord (given codec + fields) plus the supplied enums.
    fn member_schema(
        record_sig: &str,
        sub_sig: &str,
        codec: &str,
        fields: Vec<SchemaFieldJson>,
        enums: Vec<SchemaEnumJson>,
    ) -> CompiledSchema {
        let mut sub = spec_with_codec(sub_sig, codec);
        sub.fields = fields;
        let mut records = HashMap::new();
        records.insert(
            record_sig.to_string(),
            SchemaRecordJson {
                id: record_sig.to_string(),
                subrecords: vec![sub],
                ..Default::default()
            },
        );
        let mut emap = HashMap::new();
        for e in enums {
            emap.insert(e.id.clone(), e);
        }
        CompiledSchema {
            records,
            enums: emap,
        }
    }

    fn keyword_type_enum_0_18() -> SchemaEnumJson {
        let values = (0..=18)
            .map(|v| enum_value(v, &format!("kw_{v}")))
            .collect();
        make_enum("keyword_type_enum", "enum", 4, values)
    }

    fn book_dnam_flags_0_4() -> SchemaEnumJson {
        make_enum(
            "book_dnam_flags",
            "flags",
            4,
            vec![
                enum_value(1, "b0"),
                enum_value(2, "b1"),
                enum_value(4, "b2"),
                enum_value(8, "b3"),
                enum_value(16, "b4"),
            ],
        )
    }

    #[test]
    fn ignored_flag_bits_and_same_size_union_arms() {
        let schema = crate::plugin_runtime::compiled_schema_for_game_str("fo4").expect("fo4 schema");
        let errors = |record: &str, sig: &str, data: Vec<u8>| -> Vec<String> {
            struct_member_errors(record, &subrec_with_data(sig, data), None, false, Some(131), &schema)
                .into_iter()
                .map(|m| m.message)
                .collect()
        };
        // wbPackageFlags is wbFlags(..., True): bit 1 has no name and is not an error.
        let mut pkdt = vec![0u8; 12];
        pkdt[0] = 0x02;
        pkdt[4] = 18; // Type: Package
        assert_eq!(errors("PACK", "PKDT", pkdt), Vec::<String>::new());
        // AECH.DNAM: Delay Effect and State Variable Filter are both 16 bytes; KNAM picks
        // the arm, so Delay MS 100 must not be read as an unknown Filter Mode.
        let dnam = [1u32.to_le_bytes(), 0f32.to_le_bytes(), 0f32.to_le_bytes(), 100u32.to_le_bytes()].concat();
        assert!(errors("AECH", "DNAM", dnam).is_empty());
    }

    #[test]
    fn member_value_checks() {
        {
            // "KYWD \ TNAM - Type -> <Unknown: 24 $18>". TNAM = uint32 single enum field.
            let schema = member_schema(
                "KYWD",
                "TNAM",
                "uint32",
                vec![enum_field("type", "uint32", Some("keyword_type_enum"))],
                vec![keyword_type_enum_0_18()],
            );
            let sub = subrec_with_data("TNAM", 24u32.to_le_bytes().to_vec());
            let msgs: Vec<_> = struct_member_errors("KYWD", &sub, None, false, None, &schema)
                .into_iter()
                .map(|m| (m.category, m.message))
                .collect();
            assert_eq!(
                msgs,
                vec![("unknown_enum", "<Unknown: 24 $18>".to_string())]
            );

        }
        // QUST.FNAM is scope-overloaded and resolved by SIG, so an alias FNAM arrives bound to the 2-bit objective flag
        // enum. Every real alias flag above bit 1 was then reported unknown (B21_MusicPlayer's alias FNAM 0x4000 gave
        // "<Unknown: 14 $E>").
        {
            let schema =
                crate::plugin_runtime::compiled_schema_for_game_str("fo4").expect("fo4 schema");
            for raw in [0x4000_u32, 0x4, 0x10, 0x40, 0x80_0000, 0x0100_0000] {
                let sub = subrec_with_data("FNAM", raw.to_le_bytes().to_vec());
                let msgs: Vec<_> = struct_member_errors("QUST", &sub, None, false, Some(131), &schema)
                    .into_iter()
                    .map(|m| m.message)
                    .collect();
                assert!(
                    msgs.is_empty(),
                    "alias flag {raw:#x} falsely reported unknown: {msgs:?}"
                );
            }
            // A bit valid under NEITHER scope is still reported.
            let sub = subrec_with_data("FNAM", 0x8000_0000_u32.to_le_bytes().to_vec());
            let msgs: Vec<_> = struct_member_errors("QUST", &sub, None, false, Some(131), &schema)
                .into_iter()
                .map(|m| m.category)
                .collect();
            assert_eq!(msgs, vec!["unknown_flag"]);

        }
        {
            let schema = member_schema(
                "KYWD",
                "TNAM",
                "uint32",
                vec![enum_field("type", "uint32", Some("keyword_type_enum"))],
                vec![keyword_type_enum_0_18()],
            );
            let sub = subrec_with_data("TNAM", 6u32.to_le_bytes().to_vec());
            assert!(struct_member_errors("KYWD", &sub, None, false, None, &schema).is_empty());

        }
        {
            // Unknown enum on a nested struct field: struct:I,I with the enum on the second field (offset 4), proving the read
            // uses the field's offset, not 0.
            let schema = member_schema(
                "REC",
                "DNAM",
                "struct:I,I",
                vec![
                    enum_field("first", "uint32", None),
                    enum_field("type", "uint32", Some("keyword_type_enum")),
                ],
                vec![keyword_type_enum_0_18()],
            );
            // first=6 (would be "known" if read here), second=24 (unknown).
            let mut data = 6u32.to_le_bytes().to_vec();
            data.extend_from_slice(&24u32.to_le_bytes());
            let sub = subrec_with_data("DNAM", data);
            let msgs: Vec<_> = struct_member_errors("REC", &sub, None, false, None, &schema)
                .into_iter()
                .map(|m| (m.category, m.message))
                .collect();
            assert_eq!(
                msgs,
                vec![("unknown_enum", "<Unknown: 24 $18>".to_string())]
            );

        }
        {
            // BOOK.DNAM struct:B,I,I,I with the flags field at offset 0. FO76 sets bit 5 ($20) -> "<Unknown: 5 $5>".
            let schema = member_schema(
                "BOOK",
                "DNAM",
                "struct:B,I,I,I",
                vec![
                    enum_field("flags", "uint8", Some("book_dnam_flags")),
                    enum_field("teaches", "uint32", None),
                    enum_field("ox", "uint32", None),
                    enum_field("oy", "uint32", None),
                ],
                vec![book_dnam_flags_0_4()],
            );
            let mut data = vec![0x20u8]; // flags byte: bit 5
            data.extend_from_slice(&[0u8; 12]); // teaches + ox + oy
            let sub = subrec_with_data("DNAM", data);
            let msgs: Vec<_> = struct_member_errors("BOOK", &sub, None, false, None, &schema)
                .into_iter()
                .map(|m| (m.category, m.message))
                .collect();
            assert_eq!(msgs, vec![("unknown_flag", "<Unknown: 5 $5>".to_string())]);

        }
        {
            // RACE DATA Flags2-shape: u32 flags field, bits 25/26/27 unknown.
            let schema = member_schema(
                "RACE",
                "DATA",
                "uint32",
                vec![enum_field("flags", "uint32", Some("f"))],
                vec![make_enum("f", "flags", 4, vec![enum_value(1, "b0")])],
            );
            let value = (1u32 << 25) | (1u32 << 26) | (1u32 << 27);
            let sub = subrec_with_data("DATA", value.to_le_bytes().to_vec());
            let msgs: Vec<_> = struct_member_errors("RACE", &sub, None, false, None, &schema)
                .into_iter()
                .map(|m| m.message)
                .collect();
            assert_eq!(
                msgs,
                vec!["<Unknown: 25 $19>, <Unknown: 26 $1A>, <Unknown: 27 $1B>".to_string()]
            );

        }
        {
            let schema = member_schema(
                "REC",
                "DNAM",
                "uint32",
                vec![enum_field("flags", "uint32", Some("f"))],
                vec![make_enum(
                    "f",
                    "flags",
                    4,
                    vec![
                        enum_value(1, "b0"),
                        enum_value(2, "b1"),
                        enum_value(4, "b2"),
                    ],
                )],
            );
            let sub = subrec_with_data("DNAM", 0x7u32.to_le_bytes().to_vec());
            assert!(struct_member_errors("REC", &sub, None, false, None, &schema).is_empty());

        }
        {
            // struct:H,H: a 2-byte member at offset 2 with only the first present -> "Expected 2 bytes of data, found 0" for the
            // second.
            let schema = member_schema(
                "SNDR",
                "BNAM",
                "struct:H,H",
                vec![
                    enum_field("first", "uint16", None),
                    enum_field("static_attenuation", "uint16", None),
                ],
                vec![],
            );
            let sub = subrec_with_data("BNAM", vec![0, 0]); // only first member present
            let msgs: Vec<_> = struct_member_errors("SNDR", &sub, None, false, None, &schema)
                .into_iter()
                .map(|m| (m.category, m.message))
                .collect();
            assert_eq!(
                msgs,
                vec![("data_size", "Expected 2 bytes of data, found 0".to_string())]
            );

        }
        {
            let schema = member_schema(
                "SNDR",
                "BNAM",
                "struct:H,H",
                vec![
                    enum_field("first", "uint16", None),
                    enum_field("static_attenuation", "uint16", None),
                ],
                vec![],
            );
            let sub = subrec_with_data("BNAM", vec![0, 0, 0, 0]);
            assert!(struct_member_errors("SNDR", &sub, None, false, None, &schema).is_empty());

        }
        {
            // xEdit IntToHex(0).TrimLeft(['0']) == "" ⇒ no $hex segment.
            assert_eq!(unknown_int_string(0), "<Unknown: 0>");
            assert_eq!(unknown_int_string(11), "<Unknown: 11 $B>");
            assert_eq!(unknown_int_string(27), "<Unknown: 27 $1B>");

        }
    }

    fn record_spec_with_flags(sig: &str, valid_mask: u32, permissive: bool) -> SchemaRecordJson {
        SchemaRecordJson {
            id: sig.to_string(),
            record_flags: Some(SchemaRecordFlagsJson {
                valid_mask,
                permissive,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn record_flag_checks() {
        {
            // xedit_errors.txt: "KYWD \ Record Header \ Record Flags -> <Unknown: 11 $B>".
            // KYWD valid_mask 0x9020 (bits 5,12,15). FO76 sets bit 11 ($800).
            let spec = record_spec_with_flags("KYWD", 0x9020, false);
            let mut rec = record("KYWD", 0x078B_0962, None);
            rec.flags = 0x0000_0800; // bit 11
            assert_eq!(
                record_flag_error(&rec, &spec).as_deref(),
                Some("<Unknown: 11 $B>")
            );

        }
        {
            let spec = record_spec_with_flags("KYWD", 0x9020, false);
            let mut rec = record("KYWD", 0x1, None);
            rec.flags = 0x0000_8020; // bits 5 + 15, both valid
            assert_eq!(record_flag_error(&rec, &spec), None);

        }
        {
            let spec = record_spec_with_flags("REFR", 0x0000_0020, true);
            let mut rec = record("REFR", 0x1, None);
            rec.flags = 0xFFFF_FFFF;
            assert_eq!(record_flag_error(&rec, &spec), None);

        }
        {
            // record_flags() == None ⇒ warn-only contract ⇒ no emission.
            let spec = SchemaRecordJson {
                id: "REFR".to_string(),
                ..Default::default()
            };
            let mut rec = record("REFR", 0x1, None);
            rec.flags = 0xFFFF_FFFF;
            assert_eq!(record_flag_error(&rec, &spec), None);

        }
    }

    fn schema_with_record_and_enum(
        record_sig: &str,
        subrecs: Vec<SchemaSubrecordJson>,
        enum_def: SchemaEnumJson,
    ) -> CompiledSchema {
        let mut records = HashMap::new();
        records.insert(
            record_sig.to_string(),
            SchemaRecordJson {
                id: record_sig.to_string(),
                subrecords: subrecs,
                ..Default::default()
            },
        );
        let mut enums = HashMap::new();
        enums.insert(enum_def.id.clone(), enum_def);
        CompiledSchema { records, enums }
    }

}
