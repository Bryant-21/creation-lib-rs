//! Schema-driven FormID extraction for `check-errors` (xEdit `TwbFormIDChecked.Check` parity).
//!
//! Finds every FormID a subrecord holds, wherever the schema puts it: the whole payload, a
//! FormID array, a struct member, an element of an `array_struct`, a variable-length member
//! array (NPC_.OBTS includes), a union arm picked by sibling values (CTDA parameters by
//! function, CTDA reference by Run On) and the Papyrus objects inside VMAD. The caller resolves
//! each site against the load order and words the error the way xEdit does.

use crate::plugin_runtime::{
    CompiledSchema, ParsedSubrecord, RefTargetSpec, SchemaConditionJson, SchemaFieldJson,
    SchemaSubrecordJson, condition_passes, struct_token_width,
};

pub(crate) enum SiteLabel<'s> {
    /// The whole subrecord is the FormID.
    Whole,
    Field(&'s str),
    /// `Field #index`: an element of a FormID array or of an array of structs.
    Element(&'s str, usize),
    /// A path already rendered the way xEdit prints it (VMAD objects, OMOD properties).
    Path(String),
}

pub(crate) struct FormIdSite<'s> {
    pub label: SiteLabel<'s>,
    pub raw: u32,
    /// None: any target is fine, only resolution is checked (xEdit's unchecked `wbFormID`).
    pub targets: Option<RefTargetSpec<'s>>,
    /// xEdit `wbFormIDCk(..., aPersistent = True)`: the target must carry the persistent flag.
    pub persistent: bool,
}

/// A finding made while decoding: a VMAD flag outside its enum, a FormID value too short.
/// With `link` set, `message` is empty and the caller words it after reading the linked record.
pub(crate) struct ValueFinding {
    pub path: String,
    pub message: String,
    pub link: Option<Link>,
}

impl ValueFinding {
    fn message(path: String, message: String) -> Self {
        Self { path, message, link: None }
    }
    fn link(path: String, kind: LinkKind, value: i64, target: LinkTarget) -> Self {
        Self { path, message: String::new(), link: Some(Link { kind, value, target }) }
    }
}

/// A value xEdit checks against another record's contents (`wbAliasToStr`,
/// `wbConditionQuestStageToStr`, `wbPerkDATAQuestStageToStr`, `wbREFRNavmeshTriangleToStr`).
pub(crate) struct Link {
    pub kind: LinkKind,
    pub value: i64,
    pub target: LinkTarget,
}

pub(crate) enum LinkKind {
    /// A quest alias ID.
    Alias,
    /// A condition's quest stage (Parameter #1 is the quest).
    ConditionStage,
    /// A perk effect's quest stage.
    PerkStage,
    /// A navmesh triangle index; the target must be a NAVM.
    NavmeshTriangle,
    /// An NPC tint layer index; the target is its race.
    TintLayer { female: bool },
}

pub(crate) enum LinkTarget {
    /// The quest that owns the record: the QUST itself, SCEN.PNAM, PACK.QNAM, the INFO's DIAL.QNAM.
    Owner,
    /// A FormID held in the record.
    FormId(u32),
    /// The element that names the quest is missing.
    Missing,
}

fn targets_of(field: &SchemaFieldJson) -> Option<RefTargetSpec<'_>> {
    (!field.formlink_targets.is_empty()).then(|| RefTargetSpec {
        targets: &field.formlink_targets,
        null_allowed: field.null_allowed,
    })
}

fn field_label(field: &SchemaFieldJson) -> &str {
    field.display_label.as_deref().unwrap_or(field.id.as_str())
}

fn read_uint(data: &[u8], pos: usize, width: usize) -> Option<u64> {
    let bytes = data.get(pos..pos.checked_add(width)?)?;
    let mut buf = [0u8; 8];
    buf[..width.min(8)].copy_from_slice(&bytes[..width.min(8)]);
    Some(u64::from_le_bytes(buf))
}

/// The schema does not carry xEdit's `aPersistent` argument; these are the only FO4 FormID
/// definitions that set it (`wbDefinitionsFO4.pas`: XTEL door, CTDA actor/reference
/// parameters, the package target reference and QUST.ALFR).
fn persistent_site(sub_sig: &str, field_id: &str, variant_id: &str) -> bool {
    match sub_sig {
        "XTEL" => field_id == "door",
        "CTDA" => field_id.starts_with("parameter_") && matches!(variant_id, "actor" | "reference"),
        "PTDA" => variant_id == "reference",
        "ALFR" => true,
        _ => false,
    }
}

/// The schema does not carry the element names of a fixed-count `wbArray(..., ['Male', 'Female'])`;
/// in `wbDefinitionsFO4.pas` the only checked FormID one is RACE.VTCK (HCLF allows NULL).
pub(crate) fn labelled_elements(record_sig: &str, sub_sig: &str) -> Option<(&'static str, &'static [&'static str])> {
    (record_sig == "RACE" && sub_sig == "VTCK").then_some(("Voice", &["Male", "Female"]))
}

fn value_matches(cond: &SchemaConditionJson, value: u64) -> bool {
    let as_u64 = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_i64().map(|i| i as u64));
    // shortcut: PERK DATA is the one union keyed by an enum label (PRKE.Type); a lookup needs the schema here.
    let label = cond.value.as_ref().and_then(|v| v.as_str()).and_then(|s| match s {
        "QuestStage" => Some(0),
        "Ability" => Some(1),
        "EntryPoint" => Some(2),
        _ => None,
    });
    let single = cond.value.as_ref().and_then(as_u64).or(label);
    match cond.operator.as_str() {
        "in" => cond.values.iter().filter_map(as_u64).any(|v| v == value),
        "not_in" => !cond.values.iter().filter_map(as_u64).any(|v| v == value),
        "bit_set" => single.is_some_and(|mask| value & mask != 0),
        "bit_unset" => single.is_some_and(|mask| value & mask == 0),
        "eq" => single == Some(value),
        "ne" => single.is_some_and(|v| v != value),
        _ => false,
    }
}

/// A record's subrecords before the one being decoded, with the specs they are bound to.
pub(crate) type Preceding<'r, 's> = (&'r [ParsedSubrecord], Option<&'r [Option<&'s SchemaSubrecordJson>]>);

/// The value a union condition names, read from an earlier subrecord of the record: the
/// subrecord itself (`epft` is PERK.EPFT) or a fixed member of one (`type` is NOTE.DNAM's).
fn preceding_value(field: &str, preceding: Preceding<'_, '_>, form_version: Option<u16>) -> Option<u64> {
    let (subs, specs) = preceding;
    subs.iter().enumerate().rev().find_map(|(i, sub)| {
        if sub.signature.as_str().eq_ignore_ascii_case(field) && (1..=8).contains(&sub.data.len()) {
            return read_uint(&sub.data, 0, sub.data.len());
        }
        let spec = specs.and_then(|s| s[i])?;
        let member = CompiledSchema::struct_field_layout_for_data(spec, form_version, sub.data.len())
            .into_iter()
            .find(|m| m.field_id.eq_ignore_ascii_case(field))?;
        read_uint(&sub.data, member.offset, member.width)
    })
}

/// Collect the FormID sites of one subrecord bound to `spec`. `preceding` holds the
/// record's earlier subrecords, which pick the arm of a subrecord-level union.
pub(crate) fn subrecord_formid_sites<'s>(
    record_sig: &str,
    sub: &ParsedSubrecord,
    spec: &'s SchemaSubrecordJson,
    preceding: Preceding<'_, '_>,
    form_version: Option<u16>,
    quest_overlay: bool,
    schema: Option<&'s CompiledSchema>,
    sites: &mut Vec<FormIdSite<'s>>,
    findings: &mut Vec<ValueFinding>,
) {
    let data = sub.data.as_ref();
    let sub_sig = sub.signature.as_str();
    if sub_sig == "VMAD" {
        vmad_sites(record_sig, data, sites, findings);
        return;
    }
    let head = match spec.display_label.as_deref() {
        Some(label) => format!("{sub_sig} - {label}"),
        None => sub_sig.to_string(),
    };
    if let Some(link) = subrecord_link(record_sig, sub_sig, data, preceding.0) {
        let path = match sub_sig {
            "ALCA" => format!("{head} \\ Alias"),
            "XNDP" => format!("{head} \\ Triangle"),
            "TETI" => format!("{head} \\ Index"),
            _ => head.clone(),
        };
        findings.push(ValueFinding { path, message: String::new(), link: Some(link) });
    }
    if sub_sig == "OBTS" {
        obts_property_findings(record_sig, data, &head, findings);
    }
    if record_sig == "QUST" && sub_sig == "ALLA" {
        for (i, element) in data.chunks_exact(8).enumerate() {
            let alias = i32::from_le_bytes([element[4], element[5], element[6], element[7]]);
            findings.push(ValueFinding::link(format!("{head} \\ Linked Alias #{i} \\ Alias"), LinkKind::Alias, i64::from(alias), LinkTarget::Owner));
        }
    }
    if !spec.union_variants.is_empty() {
        let chosen = (spec.union_selector.as_deref() != Some("record_form_version"))
            .then(|| {
                spec.union_variants.iter().find(|v| {
                    !v.conditions.is_empty()
                        && v.conditions.iter().all(|c| {
                            preceding_value(&c.field, preceding, form_version).is_some_and(|value| value_matches(c, value))
                        })
                })
            })
            .flatten();
        // An arm the earlier subrecords do not pin down is only trusted when it is the one
        // arm of the payload's size; otherwise the payload is left unchecked.
        let fitting = spec
            .union_variants
            .iter()
            .filter(|v| codec_width(v.codec.as_deref().unwrap_or("")) == Some(data.len()))
            .count();
        let arm = chosen.or_else(|| {
            (fitting == 1)
                .then(|| spec.union_variants.iter().find(|v| codec_width(v.codec.as_deref().unwrap_or("")) == Some(data.len())))
                .flatten()
        });
        if record_sig == "PERK" && arm.is_some_and(|a| a.id == "quest_stage") {
            if data.len() < 6 {
                findings.push(ValueFinding::message(
                    format!("{head} \\ Quest + Stage \\ Quest Stage"),
                    format!("Expected 2 bytes of data, found {}", data.len().saturating_sub(4)),
                ));
            }
            if let (Some(quest), Some(stage)) = (read_uint(data, 0, 4), read_uint(data, 4, 2)) {
                findings.push(ValueFinding::link(
                    format!("{head} \\ Quest + Stage \\ Quest Stage"),
                    LinkKind::PerkStage,
                    stage as i64,
                    LinkTarget::FormId(quest as u32),
                ));
            }
        }
        let layout = match chosen {
            Some(arm) => crate::plugin_runtime::struct_field_layout_for(&spec.id, arm.codec.as_deref(), &arm.fields, form_version),
            None if spec.union_selector.as_deref() == Some("record_form_version") || fitting == 1 => {
                CompiledSchema::struct_field_layout_for_data(spec, form_version, data.len())
            }
            None => return,
        };
        for member in layout {
            if member.formlink_targets.is_empty() || member.width != 4 {
                continue;
            }
            if let Some(raw) = read_uint(data, member.offset, 4) {
                sites.push(FormIdSite {
                    label: SiteLabel::Field(member.field_id),
                    raw: raw as u32,
                    targets: Some(RefTargetSpec { targets: member.formlink_targets, null_allowed: member.null_allowed }),
                    persistent: false,
                });
            }
        }
        return;
    }
    let codec = spec.codec.as_deref().unwrap_or("");
    if codec == "omod_data" {
        omod_property_sites(data, &head, sites, findings);
        return;
    }
    if matches!(codec, "formid" | "form_id") && data.len() < 4 {
        // xEdit's size check on the FormID value (SCEN.HTID written empty).
        findings.push(ValueFinding::message(head, format!("Expected 4 bytes of data, found {}", data.len())));
        return;
    }
    match codec {
        "formid" | "form_id" if data.len() >= 4 => sites.push(FormIdSite {
            label: SiteLabel::Whole,
            raw: read_uint(data, 0, 4).unwrap_or(0) as u32,
            targets: CompiledSchema::allowed_targets_for_spec(spec),
            persistent: persistent_site(sub_sig, "", ""),
        }),
        "formid_array" if data.len() % 4 == 0 => {
            let label = spec.fields.first().map_or("", field_label);
            let named = labelled_elements(record_sig, sub_sig);
            for (i, chunk) in data.chunks_exact(4).enumerate() {
                sites.push(FormIdSite {
                    label: match named.and_then(|(element, names)| Some((element, names.get(i)?))) {
                        Some((element, name)) => SiteLabel::Path(format!("{head} \\ {element} #{i} ({name})")),
                        None if record_sig == "PACK" && sub_sig == "IDLA" => {
                            SiteLabel::Path(format!("Idle Animations \\ {head} \\ Animation #{i}"))
                        }
                        None => SiteLabel::Element(label, i),
                    },
                    raw: u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                    targets: CompiledSchema::allowed_targets_for_spec(spec),
                    persistent: false,
                });
            }
        }
        // FormID arrays with no fixed fields (FSTS DATA): the counts live in a sibling, so every word is a reference.
        "struct:" if data.len() % 4 == 0 && spec.fields.iter().all(|f| f.kind == "formid" && f.array.is_some()) => {
            let field = spec.fields.first();
            sites.extend(data.chunks_exact(4).enumerate().map(|(i, c)| FormIdSite {
                label: SiteLabel::Element(field.map_or("", field_label), i),
                raw: u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                targets: field.map(|f| RefTargetSpec {
                    targets: if f.formlink_targets.is_empty() { f.formlink_target.as_ref().map_or(&[], std::slice::from_ref) } else { &f.formlink_targets },
                    null_allowed: f.null_allowed,
                }),
                persistent: false,
            }));
        }
        // Most struct subrecords hold no FormID; skipping them keeps a full-plugin check fast.
        _ if !holds_formids(&spec.fields) => {}
        _ => {
            if let Some(tokens) = codec.strip_prefix("struct:") {
                let tokens: Vec<&str> = tokens.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
                let mut decoder = StructDecoder { sub_sig, head: &head, data, form_version, quest_overlay, schema, sites, findings };
                decoder.decode(&spec.fields, &tokens, 0, None);
            } else if let Some(tokens) = codec.strip_prefix("array_struct:") {
                let tokens: Vec<&str> = tokens.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
                let mut decoder = StructDecoder { sub_sig, head: &head, data, form_version, quest_overlay, schema, sites, findings };
                let mut pos = 0;
                let mut index = 0;
                while pos < data.len() {
                    match decoder.decode(&spec.fields, &tokens, pos, Some(index)) {
                        Some(next) if next > pos => pos = next,
                        _ => break,
                    }
                    index += 1;
                }
            }
        }
    }
}

/// Subrecords whose whole value xEdit checks against another record: a QUST alias field
/// (`wbQuestAliasToStr` / `wbQuestExternalAliasToStr`) and a placed ref's navmesh door triangle.
fn subrecord_link(record_sig: &str, sub_sig: &str, data: &[u8], preceding: &[ParsedSubrecord]) -> Option<Link> {
    let int = |width: usize| -> Option<i64> {
        let raw = read_uint(data, 0, width)?;
        Some(if width == 2 { raw as u16 as i16 as i64 } else { raw as u32 as i32 as i64 })
    };
    match (record_sig, sub_sig) {
        ("QUST", "ALFI" | "ALFA" | "ALNA" | "ALCC") => Some(Link { kind: LinkKind::Alias, value: int(4)?, target: LinkTarget::Owner }),
        ("QUST", "ALCA") => Some(Link { kind: LinkKind::Alias, value: int(2)?, target: LinkTarget::Owner }),
        ("QUST", "ALEA") => {
            // The external quest is this alias's ALEQ; an alias starts at ALST/ALLS/ALCS.
            let quest = preceding
                .iter()
                .rev()
                .take_while(|s| !matches!(s.signature.as_str(), "ALST" | "ALLS" | "ALCS"))
                .find(|s| s.signature == "ALEQ")
                .and_then(|s| read_uint(&s.data, 0, 4));
            Some(Link {
                kind: LinkKind::Alias,
                value: int(4)?,
                target: quest.map_or(LinkTarget::Missing, |q| LinkTarget::FormId(q as u32)),
            })
        }
        ("NPC_", "TETI") => {
            let latest = |sig: &str| preceding.iter().rev().find(|s| s.signature == sig);
            let female = latest("ACBS").and_then(|s| s.data.first()).is_some_and(|flags| flags & 1 != 0);
            let race = latest("RNAM").and_then(|s| read_uint(&s.data, 0, 4));
            Some(Link {
                kind: LinkKind::TintLayer { female },
                value: read_uint(data, 2, 2)? as i64,
                target: race.map_or(LinkTarget::Missing, |r| LinkTarget::FormId(r as u32)),
            })
        }
        (_, "XNDP") => Some(Link {
            kind: LinkKind::NavmeshTriangle,
            value: read_uint(data, 4, 2)? as i64,
            target: LinkTarget::FormId(read_uint(data, 0, 4)? as u32),
        }),
        _ => None,
    }
}

/// `GetObjectModPropertyEnum`: how many names the property enum of an ARMO, WEAP or NPC_ object
/// mod has (wbArmorPropertyEnum, wbWeaponPropertyEnum, wbActorPropertyEnum; dense from 0).
fn object_mod_property_count(form_sig: &[u8]) -> Option<u16> {
    match form_sig {
        b"ARMO" => Some(14),
        b"WEAP" => Some(95),
        b"NPC_" => Some(6),
        _ => None,
    }
}

/// `<Unknown>` for each object mod property (24 bytes each, the u16 Property at +8) outside the enum.
fn object_mod_property_findings(data: &[u8], mut pos: usize, count: usize, names: u16, path: &str, findings: &mut Vec<ValueFinding>) {
    for _ in 0..count {
        let Some(property) = read_uint(data, pos + 8, 2) else { return };
        if property >= u64::from(names) {
            findings.push(ValueFinding::message(path.to_string(), format!("<Unknown: {property} ${property:X}>")));
        }
        pos += 24;
    }
}

/// OBTS (`wbOBTSReq`): the template's own properties, named by the record's property enum.
fn obts_property_findings(record_sig: &str, data: &[u8], head: &str, findings: &mut Vec<ValueFinding>) {
    let Some(names) = object_mod_property_count(record_sig.as_bytes()) else { return };
    let decoded = (|| {
        let include_count = read_uint(data, 0, 4)? as usize;
        let property_count = read_uint(data, 4, 4)? as usize;
        let keywords = read_uint(data, 15, 1)? as usize;
        let pos = (16 + keywords.checked_mul(4)? + 2).checked_add(include_count.checked_mul(7)?)?;
        (pos.checked_add(property_count.checked_mul(24)?)? <= data.len()).then_some((pos, property_count))
    })();
    if let Some((pos, count)) = decoded {
        object_mod_property_findings(data, pos, count, names, &format!("{head} \\ Properties \\ Property \\ Property"), findings);
    }
}

/// OMOD DATA (`wbDefinitionsFO4.pas` OMOD + wbObjectModProperties): a property's Value 1 is an
/// unchecked FormID when its Value Type is `FormID,Int` (4) or `FormID,Float` (6).
// shortcut: only property values are checked; Attach Point / Includes Mod need static target lists if xEdit ever reports them.
fn omod_property_sites(data: &[u8], head: &str, sites: &mut Vec<FormIdSite<'_>>, findings: &mut Vec<ValueFinding>) {
    let decoded = (|| {
        let include_count = read_uint(data, 0, 4)? as usize;
        let property_count = read_uint(data, 4, 4)? as usize;
        let slots = read_uint(data, 20, 4)? as usize;
        let mut pos = 24usize.checked_add(slots.checked_mul(4)?)?;
        let items = read_uint(data, pos, 4)? as usize;
        pos = pos.checked_add(4)?.checked_add(items.checked_mul(8)?)?.checked_add(include_count.checked_mul(7)?)?;
        // The property enum follows DATA's Form Type (a signature).
        if let Some(names) = data.get(10..14).and_then(object_mod_property_count) {
            let path = format!("{head} \\ Properties \\ Property \\ Property");
            object_mod_property_findings(data, pos, property_count, names, &path, findings);
        }
        let mut values = Vec::with_capacity(property_count.min(256));
        for _ in 0..property_count {
            let value_type = *data.get(pos)?;
            let value = read_uint(data, pos + 12, 4)? as u32;
            read_uint(data, pos + 20, 4)?;
            if matches!(value_type, 4 | 6) {
                values.push(value);
            }
            pos += 24;
        }
        Some(values)
    })();
    for raw in decoded.into_iter().flatten() {
        sites.push(FormIdSite {
            label: SiteLabel::Path(format!("{head} \\ Properties \\ Property \\ Value 1")),
            raw,
            targets: None,
            persistent: false,
        });
    }
}

fn holds_formids(fields: &[SchemaFieldJson]) -> bool {
    fields.iter().any(|f| {
        !f.formlink_targets.is_empty()
            || holds_formids(&f.fields)
            || f.union_variants.iter().any(|v| v.codec.as_deref() == Some("formid") || holds_formids(&v.fields))
    })
}

struct StructDecoder<'a, 's, 'v> {
    sub_sig: &'a str,
    /// `SUB - Label`, the start of every finding path.
    head: &'a str,
    data: &'a [u8],
    form_version: Option<u16>,
    /// The game has xEdit's `wbConditionQuestOverlay` (FO4, FO76, Starfield).
    quest_overlay: bool,
    schema: Option<&'s CompiledSchema>,
    sites: &'v mut Vec<FormIdSite<'s>>,
    findings: &'v mut Vec<ValueFinding>,
}

impl<'s> StructDecoder<'_, 's, '_> {
    fn push(&mut self, field: &'s SchemaFieldJson, index: Option<usize>, raw: u32, targets: Option<RefTargetSpec<'s>>, persistent: bool) {
        let label = match index {
            Some(i) => SiteLabel::Element(field_label(field), i),
            None => SiteLabel::Field(field_label(field)),
        };
        self.sites.push(FormIdSite { label, raw, targets, persistent });
    }

    /// Decode one struct (`fields` against codec `tokens`) starting at `pos`; returns the
    /// offset after it, or None when the bytes run out or the layout is not decodable. Fixed
    /// members take one codec token each and member arrays (`field.array`) take none and sit
    /// inline. Trailing members past the last token (a `bytes` tail) are not decoded.
    fn decode(&mut self, fields: &'s [SchemaFieldJson], tokens: &[&str], mut pos: usize, index: Option<usize>) -> Option<usize> {
        if fields.iter().filter(|f| f.array.is_none()).count() < tokens.len() {
            return None;
        }
        let mut values: Vec<(&str, u64)> = Vec::with_capacity(tokens.len());
        // (union member, raw value, token width, sites pushed before it)
        let mut unions: Vec<(&'s SchemaFieldJson, u64, usize, usize)> = Vec::new();
        let mut tokens = tokens.iter();
        for field in fields {
            if let Some(array) = &field.array {
                let count = match (&array.count_field, &array.count_codec) {
                    (Some(name), _) => values.iter().find(|(id, _)| id == name)?.1 as usize,
                    (None, Some(codec)) => {
                        let width = codec_width(codec)?;
                        let count = read_uint(self.data, pos, width)? as usize;
                        pos += width;
                        count
                    }
                    // A trailing array without a count runs to the end of the payload; nothing
                    // after it can be located, so it is the last member decoded.
                    (None, None) => usize::MAX,
                };
                let element_tokens: Vec<&str> = array
                    .element_codec
                    .as_deref()
                    .unwrap_or("")
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .collect();
                for i in 0..count {
                    if pos >= self.data.len() {
                        break;
                    }
                    if field.fields.is_empty() {
                        let width = element_tokens.first().and_then(|t| struct_token_width(t))?;
                        let raw = read_uint(self.data, pos, width)?;
                        if width == 4 && targets_of(field).is_some() {
                            self.push(field, Some(i), raw as u32, targets_of(field), false);
                        }
                        pos += width;
                    } else {
                        pos = self.decode(&field.fields, &element_tokens, pos, Some(i))?;
                    }
                }
                continue;
            }
            let Some(token) = tokens.next() else { break };
            if self.form_version.is_some()
                && !field.presence_conditions.iter().all(|c| condition_passes(c, self.form_version))
            {
                continue;
            }
            let width = struct_token_width(token)?;
            let raw = read_uint(self.data, pos, width)?;
            values.push((field.id.as_str(), raw));
            if !field.union_variants.is_empty() {
                unions.push((field, raw, width, self.sites.len()));
            } else if width == 4 && targets_of(field).is_some() {
                let persistent = persistent_site(self.sub_sig, &field.id, "");
                self.push(field, index, raw as u32, targets_of(field), persistent);
            }
            pos += width;
        }
        // A union arm is chosen by sibling values that may follow it in the struct (CTDA
        // parameters by function and flags), so arms are resolved once the struct is read.
        let findings_before = self.findings.len();
        for (field, raw, token_width, sites_before) in unions {
            let value_of = |name: &str| values.iter().find(|(id, _)| *id == name).map(|(_, v)| *v);
            let Some(variant) = field.union_variants.iter().find(|v| {
                v.conditions.iter().all(|c| value_of(&c.field).is_some_and(|v| value_matches(c, v)))
            }) else {
                // An index decider (`wbTypeDecider`: one arm per value of a sibling) out of range.
                let selector = field.union_variants.first().and_then(|v| v.conditions.first()).map(|c| c.field.as_str());
                let by_index = field.union_variants.iter().all(|v| {
                    matches!(v.conditions.as_slice(), [c] if c.operator == "eq" && Some(c.field.as_str()) == selector)
                });
                if by_index && selector.and_then(value_of).is_some() {
                    self.findings.push(ValueFinding::message(
                        format!("{} \\ {}", self.head, field_label(field)),
                        "Union could not be resolved".to_string(),
                    ));
                }
                continue;
            };
            // An arm wider or narrower than its codec token (NAVI.NVMI island data) moves every
            // later member; what was read past it is not trustworthy.
            if codec_width(variant.codec.as_deref().unwrap_or("")) != Some(token_width) {
                self.sites.truncate(sites_before);
                self.findings.truncate(findings_before);
                return None;
            }
            let path = || format!("{} \\ {}", self.head, field_label(field));
            if self.sub_sig == "CTDA"
                && let Some(enum_def) = variant.fields.first().and_then(|f| self.schema?.enums.get(f.enum_ref.as_deref()?))
                && enum_def.label_for_value(i128::from(raw as u32)).is_none()
            {
                self.findings.push(ValueFinding::message(path(), format!("<Unknown: {raw} ${raw:X}>")));
            }
            match variant.id.as_str() {
                // wbConditionAliasToStr / wbPackageLocationAliasToStr: the owning quest's aliases.
                "alias" | "ref_alias" | "loc_alias" | "ref_collection_alias" => {
                    let value = if token_width == 2 { raw as u16 as i16 as i64 } else { raw as u32 as i32 as i64 };
                    self.findings.push(ValueFinding::link(path(), LinkKind::Alias, value, LinkTarget::Owner));
                }
                // wbConditionQuestStageToStr: a stage of the quest in Parameter #1.
                "quest_stage" if self.sub_sig == "CTDA" => {
                    let quest = value_of("parameter_1").unwrap_or(0) as u32;
                    let target = if quest == 0 && self.quest_overlay { LinkTarget::Owner } else { LinkTarget::FormId(quest) };
                    self.findings.push(ValueFinding::link(path(), LinkKind::ConditionStage, raw as u32 as i64, target));
                }
                _ => {}
            }
            if variant.codec.as_deref() != Some("formid") {
                continue;
            }
            // xEdit `wbConditionQuestOverlay`: a NULL quest parameter means the quest the
            // condition belongs to (the QUST itself, SCEN.PNAM, PACK.QNAM, the INFO's DIAL).
            if self.quest_overlay && self.sub_sig == "CTDA" && variant.id == "quest" && raw == 0 {
                continue;
            }
            let Some(arm) = variant.fields.first() else { continue };
            let mut targets = targets_of(arm).or_else(|| Some(RefTargetSpec { targets: &[], null_allowed: true }));
            // GetEventData: Parameter #1's low word is the event function (wbEventFunctionEnum),
            // which decides what Parameter #2 holds.
            if self.sub_sig == "CTDA" && field.id == "parameter_2" && variant.id == "event_data" {
                let only = match value_of("parameter_1").unwrap_or(0) & 0xFFFF {
                    2 | 4 => continue, // GetValue, GetItemValue: unused
                    1 => "FLST",       // IsInList
                    3 => "KYWD",       // HasKeyword
                    _ => "",           // GetIsID: any form the schema lists
                };
                if let Some(i) = arm.formlink_targets.iter().position(|t| t == only) {
                    targets = Some(RefTargetSpec { targets: &arm.formlink_targets[i..=i], null_allowed: false });
                }
            }
            let persistent = persistent_site(self.sub_sig, &field.id, &variant.id);
            self.push(field, index, raw as u32, targets, persistent);
        }
        Some(pos)
    }
}

pub(crate) fn codec_width(codec: &str) -> Option<usize> {
    match codec {
        "uint8" | "int8" | "bool" => Some(1),
        "uint16" | "int16" => Some(2),
        "uint32" | "int32" | "float32" | "formid" => Some(4),
        "empty" => Some(0),
        other => match other.strip_prefix("struct:") {
            Some(tokens) => tokens.split(',').map(|t| struct_token_width(t.trim())).sum(),
            None => struct_token_width(other),
        },
    }
}

/// The string ID a subrecord holds when its plugin is localized: an `lstring` subrecord, or a
/// union whose arm is chosen by the editor ID's first letter (GMST.DATA is an lstring for
/// `s...` settings).
pub(crate) fn lstring_id(
    sub: &ParsedSubrecord,
    spec: &SchemaSubrecordJson,
    editor_id: Option<&str>,
    preceding: Preceding<'_, '_>,
    form_version: Option<u16>,
) -> Option<u32> {
    let id = read_uint(&sub.data, 0, 4).filter(|_| sub.data.len() == 4)? as u32;
    if spec.codec.as_deref() == Some("lstring") {
        return Some(id);
    }
    if spec.union_selector.as_deref() != Some("editor_id_prefix") {
        // PERK.EPFD: an arm chosen by an earlier subrecord (EPFT).
        let arm = spec.union_variants.iter().find(|v| {
            !v.conditions.is_empty()
                && v.conditions.iter().all(|c| preceding_value(&c.field, preceding, form_version).is_some_and(|value| value_matches(c, value)))
        })?;
        return (arm.codec.as_deref() == Some("lstring")).then_some(id);
    }
    let prefix = editor_id?.get(..1)?.to_ascii_lowercase();
    let arm = spec.union_variants.iter().find(|v| {
        v.conditions.iter().all(|c| {
            let listed = c.values.iter().any(|v| v.as_str() == Some(prefix.as_str()));
            match c.operator.as_str() {
                "in" => listed,
                "not_in" => !listed,
                _ => false,
            }
        })
    })?;
    (arm.codec.as_deref() == Some("lstring")).then_some(id)
}

/// Byte-level walk of an FO4 VMAD (`wbDefinitionsFO4.pas` wbVMAD / wbVMADFragmented*): reports
/// every Papyrus object FormID and every property/script flag outside its enum. A payload that
/// does not decode is left alone; the subrecord-size checks own that case.
struct Vmad<'a, 's, 'v> {
    data: &'a [u8],
    pos: usize,
    object_format: u16,
    sites: &'v mut Vec<FormIdSite<'s>>,
    findings: &'v mut Vec<ValueFinding>,
}

const VMAD_PREFIX: &str = "VMAD - Virtual Machine Adapter";

impl Vmad<'_, '_, '_> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        let v = read_uint(self.data, self.pos, 2)? as u16;
        self.pos += 2;
        Some(v)
    }
    fn u32(&mut self) -> Option<u32> {
        let v = read_uint(self.data, self.pos, 4)? as u32;
        self.pos += 4;
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        (self.pos + n <= self.data.len()).then(|| self.pos += n)
    }
    fn string(&mut self) -> Option<()> {
        let len = self.u16()? as usize;
        self.skip(len)
    }
    fn count(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= self.data.len().saturating_sub(self.pos)).then_some(n)
    }

    fn object(&mut self, path: &str) -> Option<()> {
        let (raw, alias, arm) = if self.object_format == 1 {
            let raw = self.u32()?;
            let alias = self.u16()?;
            self.skip(2)?;
            (raw, alias, "Object v1")
        } else {
            self.skip(2)?;
            let alias = self.u16()?;
            (self.u32()?, alias, "Object v2")
        };
        self.sites.push(FormIdSite {
            label: SiteLabel::Path(format!("{path} \\ Object Union \\ {arm} \\ FormID")),
            raw,
            targets: None,
            persistent: false,
        });
        // wbScriptObjectAliasToStr: an alias of the quest the object's FormID names.
        self.findings.push(ValueFinding::link(
            format!("{path} \\ Object Union \\ {arm} \\ Alias"),
            LinkKind::Alias,
            alias as i16 as i64,
            LinkTarget::FormId(raw),
        ));
        Some(())
    }

    fn flags(&mut self, path: &str, valid: fn(u8) -> bool) -> Option<()> {
        let flags = self.u8()?;
        if !valid(flags) {
            self.findings.push(ValueFinding::message(
                format!("{path} \\ Flags"),
                if flags == 0 { "<Unknown: 0>".to_string() } else { format!("<Unknown: {flags} ${flags:X}>") },
            ));
        }
        Some(())
    }

    fn value(&mut self, kind: u8, path: &str) -> Option<()> {
        match kind {
            0 | 6 => Some(()),
            1 => self.object(&format!("{path} \\ Value")),
            2 => self.string(),
            3 | 4 | 16 => self.skip(4),
            5 => self.skip(1),
            7 => self.structure(&format!("{path} \\ Value \\ Struct")),
            11 => {
                let path = format!("{path} \\ Value \\ Array of Object");
                for _ in 0..self.count()? {
                    self.object(&path)?;
                }
                Some(())
            }
            12 => {
                for _ in 0..self.count()? {
                    self.string()?;
                }
                Some(())
            }
            13 | 14 => {
                let n = self.count()?;
                self.skip(n.checked_mul(4)?)
            }
            15 => {
                let n = self.count()?;
                self.skip(n)
            }
            17 => {
                let path = format!("{path} \\ Value \\ Array of Struct \\ Struct");
                for _ in 0..self.count()? {
                    self.structure(&path)?;
                }
                Some(())
            }
            _ => None,
        }
    }

    fn structure(&mut self, path: &str) -> Option<()> {
        let path = format!("{path} \\ Member");
        for _ in 0..self.count()? {
            self.string()?;
            let kind = self.u8()?;
            self.flags(&path, property_flag_valid)?;
            self.value(kind, &path)?;
        }
        Some(())
    }

    fn properties(&mut self, path: &str) -> Option<()> {
        let path = format!("{path} \\ Properties \\ Property");
        for _ in 0..self.u16()? {
            self.string()?;
            let kind = self.u8()?;
            self.flags(&path, property_flag_valid)?;
            self.value(kind, &path)?;
        }
        Some(())
    }

    fn script(&mut self, path: &str) -> Option<()> {
        self.string()?;
        self.flags(path, |f| f <= 3)?;
        self.properties(path)
    }

    fn simple_fragments(&mut self, count: usize) -> Option<()> {
        for _ in 0..count {
            self.skip(1)?;
            self.string()?;
            self.string()?;
        }
        Some(())
    }

    fn fragments(&mut self, record_sig: &str) -> Option<()> {
        let base = format!("{VMAD_PREFIX} \\ Script Fragments");
        match record_sig {
            "INFO" | "PACK" | "SCEN" => {
                self.skip(1)?;
                let flags = self.u8()?;
                self.script(&format!("{base} \\ Script"))?;
                self.simple_fragments(flags.count_ones() as usize)?;
                if record_sig == "SCEN" {
                    for _ in 0..self.u16()? {
                        self.skip(6)?;
                        self.string()?;
                        self.string()?;
                    }
                }
            }
            "PERK" | "TERM" => {
                self.skip(1)?;
                self.script(&format!("{base} \\ Script"))?;
                for _ in 0..self.u16()? {
                    self.skip(5)?;
                    self.string()?;
                    self.string()?;
                }
            }
            "QUST" => {
                self.skip(1)?;
                let fragment_count = self.u16()?;
                let name_len = read_uint(self.data, self.pos, 2)?;
                self.string()?;
                if name_len > 0 {
                    let path = format!("{base} \\ Script \\ Script Data");
                    self.flags(&path, |f| f <= 3)?;
                    self.properties(&path)?;
                }
                for _ in 0..fragment_count {
                    self.skip(9)?;
                    self.string()?;
                    self.string()?;
                }
                let alias_path = format!("{base} \\ Aliases \\ Alias");
                for _ in 0..self.u16()? {
                    self.object(&format!("{alias_path} \\ Object"))?;
                    self.skip(2)?;
                    let format = self.u16()?;
                    let outer = std::mem::replace(&mut self.object_format, format);
                    for _ in 0..self.u16()? {
                        self.script(&format!("{alias_path} \\ Alias Scripts \\ Script"))?;
                    }
                    self.object_format = outer;
                }
            }
            _ => {}
        }
        Some(())
    }
}

/// xEdit FO4 property/member flags: `wbEnum(['', 'Edited', '', 'Removed'])`, so only 1 and 3
/// have names; an unnamed value prints as `<Unknown: N>`.
fn property_flag_valid(flags: u8) -> bool {
    matches!(flags, 1 | 3)
}

fn vmad_sites<'s>(record_sig: &str, data: &[u8], sites: &mut Vec<FormIdSite<'s>>, findings: &mut Vec<ValueFinding>) {
    let Some(object_format) = read_uint(data, 2, 2) else { return };
    let (site_count, finding_count) = (sites.len(), findings.len());
    let mut vmad = Vmad { data, pos: 4, object_format: object_format as u16, sites, findings };
    let decoded = (|| {
        let scripts = format!("{VMAD_PREFIX} \\ Scripts \\ Script");
        for _ in 0..vmad.u16()? {
            vmad.script(&scripts)?;
        }
        if vmad.pos < data.len() {
            vmad.fragments(record_sig)?;
        }
        Some(())
    })();
    // Values read past a misparse are noise, not findings.
    if decoded.is_none() {
        sites.truncate(site_count);
        findings.truncate(finding_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_runtime::compiled_schema_for_game_str;
    use bytes::Bytes;
    use smol_str::SmolStr;

    fn sub(sig: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord { signature: SmolStr::new(sig), data: Bytes::from(data), semantic_type: None }
    }

    fn spec<'s>(schema: &'s CompiledSchema, record: &str, sub_sig: &str) -> &'s SchemaSubrecordJson {
        schema.records[record].subrecords.iter().find(|s| s.id == sub_sig).unwrap()
    }

    fn sites_of<'s>(
        record: &str,
        s: &ParsedSubrecord,
        spec: &'s SchemaSubrecordJson,
        preceding: &[ParsedSubrecord],
    ) -> (Vec<FormIdSite<'s>>, Vec<ValueFinding>) {
        let (mut sites, mut findings) = (Vec::new(), Vec::new());
        subrecord_formid_sites(record, s, spec, (preceding, None), Some(131), true, None, &mut sites, &mut findings);
        (sites, findings)
    }

    #[test]
    fn union_arm_narrower_than_its_token_stops_the_struct() {
        // NVMI: no island data, so the island union takes 0 bytes, not its 4-byte token; the
        // Parent World / Pathing Cell members after it must not be read.
        let schema = compiled_schema_for_game_str("fo4").unwrap();
        let mut data = 0x0100_0900u32.to_le_bytes().to_vec();
        data.extend([0u8; 20]); // flags, approx location, preferred
        data.extend([0u8; 12]); // three empty link arrays
        data.push(0); // has island data: no
        data.extend(0x0100_0ABCu32.to_le_bytes());
        data.extend(0x0100_0DEFu32.to_le_bytes());
        let (sites, _) = sites_of("NAVI", &sub("NVMI", data), spec(&schema, "NAVI", "NVMI"), &[]);
        assert_eq!(sites.iter().map(|s| s.raw).collect::<Vec<_>>(), [0x0100_0900]);
    }

    #[test]
    fn subrecord_union_arm_follows_an_earlier_subrecord() {
        // PERK EPFD: EPFT 3 picks the Leveled Item arm; EPFT 1 is a float; no EPFT, no arm.
        let schema = compiled_schema_for_game_str("fo4").unwrap();
        let epfd = spec(&schema, "PERK", "EPFD");
        let data = 0x0100_0123u32.to_le_bytes().to_vec();
        let (sites, _) = sites_of("PERK", &sub("EPFD", data.clone()), epfd, &[sub("EPFT", vec![3])]);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].targets.as_ref().unwrap().targets, ["LVLI".to_string()]);
        assert!(sites_of("PERK", &sub("EPFD", data.clone()), epfd, &[sub("EPFT", vec![1])]).0.is_empty());
        assert!(sites_of("PERK", &sub("EPFD", data), epfd, &[]).0.is_empty());
    }

    #[test]
    fn tint_layer_link_and_labelled_voices() {
        let schema = compiled_schema_for_game_str("fo4").unwrap();
        let preceding = [sub("ACBS", vec![1, 0, 0, 0]), sub("RNAM", 0x0001_3746u32.to_le_bytes().to_vec())];
        let (_, findings) = sites_of("NPC_", &sub("TETI", vec![0, 0, 0x1B, 0x06]), spec(&schema, "NPC_", "TETI"), &preceding);
        let link = findings[0].link.as_ref().unwrap();
        assert!(matches!(link.kind, LinkKind::TintLayer { female: true }));
        assert!(matches!(link.target, LinkTarget::FormId(0x0001_3746)));
        assert_eq!((link.value, findings[0].path.ends_with("\\ Index")), (1563, true));

        let (sites, _) = sites_of("RACE", &sub("VTCK", vec![0; 8]), spec(&schema, "RACE", "VTCK"), &[]);
        let labels: Vec<_> = sites.iter().map(|s| match &s.label { SiteLabel::Path(p) => p.clone(), _ => String::new() }).collect();
        assert_eq!(labels, ["VTCK - Voices \\ Voice #0 (Male)", "VTCK - Voices \\ Voice #1 (Female)"]);
    }

    #[test]
    fn short_formid_and_lstring_ids() {
        let schema = compiled_schema_for_game_str("fo4").unwrap();
        let (sites, findings) = sites_of("CELL", &sub("LTMP", Vec::new()), spec(&schema, "CELL", "LTMP"), &[]);
        assert!(sites.is_empty());
        assert_eq!(findings[0].message, "Expected 4 bytes of data, found 0");

        let data = spec(&schema, "GMST", "DATA");
        let value = sub("DATA", 0x0003_386Bu32.to_le_bytes().to_vec());
        assert_eq!(lstring_id(&value, data, Some("sSocialSpellFailureMsg\0"), (&[], None), Some(131)), Some(0x0003_386B));
        assert_eq!(lstring_id(&value, data, Some("iMaxLevel\0"), (&[], None), Some(131)), None);
        assert_eq!(lstring_id(&sub("FULL", vec![7, 0, 0, 0]), spec(&schema, "WEAP", "FULL"), None, (&[], None), Some(131)), Some(7));

        // PERK.EPFD holds a string ID only when the preceding EPFT selects the lstring arm.
        let epfd = spec(&schema, "PERK", "EPFD");
        let lstring_type = epfd.union_variants.iter().find(|v| v.codec.as_deref() == Some("lstring")).unwrap().conditions[0].value.as_ref().unwrap().as_u64().unwrap() as u8;
        let value = sub("EPFD", 0x0003_27A4u32.to_le_bytes().to_vec());
        let epft = |t: u8| vec![sub("EPFT", vec![t])];
        assert_eq!(lstring_id(&value, epfd, None, (&epft(lstring_type), None), Some(131)), Some(0x0003_27A4));
        assert_eq!(lstring_id(&value, epfd, None, (&epft(1), None), Some(131)), None);
    }

    #[test]
    fn member_arrays_inside_a_struct() {
        // NPC_.OBTS: fixed header, an inline keyword array, then `include_count` includes.
        let schema = compiled_schema_for_game_str("fo4").unwrap();
        let mut data = 2u32.to_le_bytes().to_vec(); // include count
        data.extend(0u32.to_le_bytes()); // property count
        data.extend([0u8; 7]); // levels, parent index, default
        data.push(1); // keyword count
        data.extend(0x0100_0001u32.to_le_bytes());
        data.extend([0, 0]); // min level for ranks, alt levels per tier
        for object in [0x0100_0002u32, 0x0100_0003] {
            data.extend(object.to_le_bytes());
            data.extend([0, 0, 0]);
        }
        let (sites, _) = sites_of("NPC_", &sub("OBTS", data), spec(&schema, "NPC_", "OBTS"), &[]);
        assert_eq!(sites.iter().map(|s| s.raw).collect::<Vec<_>>(), [0x0100_0001, 0x0100_0002, 0x0100_0003]);
    }
}
