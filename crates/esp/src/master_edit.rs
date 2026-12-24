use super::*;

fn visit_vmad_values(value: &mut JsonValue, rewrite: &mut dyn FnMut(u32) -> Option<u32>) -> usize {
    match value {
        JsonValue::Array(values) => values
            .iter_mut()
            .map(|value| visit_vmad_values(value, rewrite))
            .sum(),
        JsonValue::Object(object) => {
            let mut changed = 0;
            if let Some(value) = object.get_mut("FormID") {
                if let Some(raw) = parse_vmad_formid(Some(value), &[], "") {
                    if let Some(replacement) =
                        rewrite(raw).filter(|replacement| *replacement != raw)
                    {
                        *value = serde_json::json!({"raw": format!("{replacement:08X}")});
                        changed += 1;
                    }
                }
            }
            for (key, value) in object {
                if key != "FormID" {
                    changed += visit_vmad_values(value, rewrite);
                }
            }
            changed
        }
        _ => 0,
    }
}

fn rewrite_vmad(
    data: &[u8],
    signature: &str,
    rewrite: &mut dyn FnMut(u32) -> Option<u32>,
) -> Result<Option<Vec<u8>>, String> {
    let mut payload =
        authoring::authoring_serialize::compact_vmad_payload_json(data, &[], "", Some(signature))
            .ok_or_else(|| format!("Cannot edit masters: undecodable {signature} VMAD"))?;
    if payload.get("raw_hex").is_some() || payload.get("tail_hex").is_some() {
        return Err(format!(
            "Cannot edit masters: incomplete {signature} VMAD reference coverage"
        ));
    }
    if visit_vmad_values(&mut payload, rewrite) == 0 {
        return Ok(None);
    }
    build_vmad_bytes_from_payload(&payload, &[], "")
        .map(Some)
        .ok_or_else(|| format!("Cannot encode remapped {signature} VMAD"))
}

fn rewrite_omod(
    data: &[u8],
    rewrite: &mut dyn FnMut(u32) -> Option<u32>,
) -> Result<Option<Vec<u8>>, String> {
    let invalid = || "Cannot edit masters: unsupported OMOD DATA layout".to_string();
    let read = |offset: usize| -> Result<usize, String> {
        let bytes: [u8; 4] = data
            .get(offset..offset + 4)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap();
        Ok(u32::from_le_bytes(bytes) as usize)
    };
    let includes = read(0)?;
    let properties = read(4)?;
    let slots = read(20)?;
    let include_start = 28 + slots * 4;
    let property_start = include_start + includes * 7;
    if property_start + properties * 24 != data.len() {
        return Err(invalid());
    }
    let mut offsets = vec![16];
    offsets.extend((0..slots).map(|index| 24 + index * 4));
    offsets.extend((0..includes).map(|index| include_start + index * 7));
    for index in 0..properties {
        let offset = property_start + index * 24;
        match data[offset] {
            4 | 6 => offsets.push(offset + 12),
            0 | 1 | 2 | 5 => {}
            _ => return Err(invalid()),
        }
    }
    let mut result = None;
    for offset in offsets {
        let raw = read(offset)? as u32;
        if let Some(replacement) = rewrite(raw).filter(|value| *value != raw) {
            let bytes = result.get_or_insert_with(|| data.to_vec());
            bytes[offset..offset + 4].copy_from_slice(&replacement.to_le_bytes());
        }
    }
    Ok(result)
}

/// An object template's keywords, included mods and FormID properties.
fn rewrite_template(
    data: &[u8],
    rewrite: &mut dyn FnMut(u32) -> Option<u32>,
) -> Result<Option<Vec<u8>>, String> {
    let invalid = || "Cannot edit masters: unsupported OBTS layout".to_string();
    let read = |offset: usize| -> Result<usize, String> {
        let bytes: [u8; 4] = data.get(offset..offset + 4).ok_or_else(invalid)?.try_into().unwrap();
        Ok(u32::from_le_bytes(bytes) as usize)
    };
    let (includes, properties) = (read(0)?, read(4)?);
    let keywords = usize::from(*data.get(15).ok_or_else(invalid)?);
    let include_start = 16 + keywords * 4 + 2;
    let property_start = include_start + includes * 7;
    if property_start + properties * 24 != data.len() {
        return Err(invalid());
    }
    let offsets = (0..keywords)
        .map(|index| 16 + index * 4)
        .chain((0..includes).map(|index| include_start + index * 7))
        .chain((0..properties).map(|index| property_start + index * 24).filter(|offset| matches!(data[*offset], 4 | 6)).map(|offset| offset + 12));
    let mut result = None;
    for offset in offsets {
        let raw = read(offset)? as u32;
        if let Some(replacement) = rewrite(raw).filter(|value| *value != raw) {
            let bytes = result.get_or_insert_with(|| data.to_vec());
            bytes[offset..offset + 4].copy_from_slice(&replacement.to_le_bytes());
        }
    }
    Ok(result)
}

fn rewrite_items(
    items: &mut [ParsedItem],
    schema: Option<&CompiledSchema>,
    headers: bool,
    rewrite: &mut dyn FnMut(u32) -> Option<u32>,
) -> Result<(), String> {
    for item in items {
        match item {
            ParsedItem::Group(group) => {
                if headers && matches!(group.group_type, 1 | 6 | 7 | 8 | 9 | 10) {
                    if let Some(replacement) = rewrite(u32::from_le_bytes(group.label)) {
                        group.label = replacement.to_le_bytes();
                    }
                }
                rewrite_items(&mut group.children, schema, headers, rewrite)?;
            }
            ParsedItem::Record(record) => {
                if record.parse_error.is_some() {
                    return Err(format!(
                        "Cannot edit masters: {} {:08X} has a parse error",
                        record.signature, record.form_id
                    ));
                }
                if headers && record.signature != "NAVI" {
                    if let Some(replacement) = rewrite(record.form_id) {
                        record.form_id = replacement;
                    }
                }
                let mut changed = false;
                for subrecord in &mut record.subrecords {
                    if subrecord.signature == "VMAD" {
                        if let Some(bytes) =
                            rewrite_vmad(&subrecord.data, record.signature.as_str(), rewrite)?
                        {
                            subrecord.data = Bytes::from(bytes);
                            changed = true;
                        }
                    }
                    if subrecord.signature == "OBTS" {
                        if let Some(bytes) = rewrite_template(&subrecord.data, rewrite)? {
                            subrecord.data = Bytes::from(bytes);
                            changed = true;
                        }
                    }
                    // A radio scene's DMAX is its sound output, any other one a float; no float in use is that close to zero.
                    if record.signature == "SCEN" && subrecord.signature == "DMAX" && subrecord.data.len() == 4 && subrecord.data[3] < 0x20 {
                        let raw = u32::from_le_bytes(subrecord.data[..].try_into().unwrap());
                        if let Some(replacement) = (raw != 0).then(|| rewrite(raw)).flatten().filter(|value| *value != raw) {
                            subrecord.data = Bytes::copy_from_slice(&replacement.to_le_bytes());
                            changed = true;
                        }
                    }
                    if record.signature == "OMOD" && subrecord.signature == "DATA" {
                        if let Some(bytes) = rewrite_omod(&subrecord.data, rewrite)? {
                            subrecord.data = Bytes::from(bytes);
                            changed = true;
                        }
                    }
                }
                changed |= rewrite_referenced_form_ids_in_subrecords(
                    record.signature.as_str(),
                    &mut record.subrecords,
                    schema,
                    rewrite,
                );
                if changed {
                    record.raw_payload = None;
                }
            }
        }
    }
    Ok(())
}

fn schema_for_edit(slot: &NativePluginSlot) -> Result<Option<Arc<CompiledSchema>>, String> {
    if slot.lazy.is_some() {
        return Err(
            "Master edits require a fully loaded plugin; reopen without lazy_index".to_string(),
        );
    }
    slot.parsed
        .game
        .as_deref()
        .map(compiled_schema_for_game)
        .transpose()
        .map_err(|error| error.to_string())
}

pub(super) fn copy_record(
    record: &mut ParsedRecord,
    source_masters: &[String],
    source_plugin_name: &str,
    target_masters: &[String],
    source_own_index: u8,
    schema: Option<&CompiledSchema>,
) -> Result<(), String> {
    let mut items = [ParsedItem::Record(record.clone())];
    let mut rewrite = |raw: u32| {
        let replacement = remap_formid_for_copy(
            raw, source_masters, source_plugin_name, target_masters, source_own_index,
        );
        (raw != replacement).then_some(replacement)
    };
    rewrite_items(&mut items, schema, true, &mut rewrite)?;
    let [ParsedItem::Record(remapped)] = items else { unreachable!() };
    *record = remapped;
    Ok(())
}

pub(super) fn remap(
    slot: &mut NativePluginSlot,
    old: &[String],
    new: &[String],
) -> Result<(), String> {
    let schema = schema_for_edit(slot)?;
    let mut items = slot.parsed.root_items.clone();
    let mut overridden_forms = slot.parsed.header.overridden_forms.clone();
    let mut missing = BTreeSet::new();
    let mut rewrite = |raw: u32| {
        if raw != 0 && raw != u32::MAX {
            if let Some(master) = old.get((raw >> 24) as usize) {
                if !new
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(master))
                {
                    missing.insert(master.clone());
                    return None;
                }
            }
        }
        let replacement = remap_formid_index(raw, old, new, old.len() as u8, new.len() as u8);
        (replacement != raw).then_some(replacement)
    };
    rewrite_items(&mut items, schema.as_deref(), true, &mut rewrite)?;
    for raw in &mut overridden_forms {
        if let Some(replacement) = rewrite(*raw) {
            *raw = replacement;
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "Cannot remove masters still used by records or parent groups: {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    slot.parsed.root_items = items;
    slot.parsed.header.overridden_forms = overridden_forms;
    slot.parsed.header.raw_subrecords.clear();
    Ok(())
}

pub(super) fn used_indices(slot: &NativePluginSlot) -> Result<Vec<u8>, String> {
    let schema = schema_for_edit(slot)?;
    let own_index = slot.parsed.header.masters.len();
    let mut used = BTreeSet::new();
    let mut visit = |raw: u32| {
        let index = (raw >> 24) as u8;
        if raw != 0 && (index as usize) < own_index {
            used.insert(index);
        }
        None
    };
    rewrite_items(
        &mut slot.parsed.root_items.clone(),
        schema.as_deref(),
        true,
        &mut visit,
    )?;
    for raw in &slot.parsed.header.overridden_forms {
        visit(*raw);
    }
    Ok(used.into_iter().collect())
}

pub(super) fn null_refs(slot: &mut NativePluginSlot, index: u8) -> Result<usize, String> {
    let schema = schema_for_edit(slot)?;
    let mut items = slot.parsed.root_items.clone();
    let mut count = 0;
    let mut rewrite = |raw: u32| {
        if raw != 0 && raw != u32::MAX && (raw >> 24) as u8 == index {
            count += 1;
            Some(0)
        } else {
            None
        }
    };
    rewrite_items(&mut items, schema.as_deref(), false, &mut rewrite)?;
    slot.parsed.root_items = items;
    slot.parsed
        .header
        .overridden_forms
        .retain(|raw| (*raw >> 24) as u8 != index);
    slot.parsed.header.raw_subrecords.clear();
    Ok(count)
}

/// Nulls every reference to one of `form_ids` inside the `referrers` records (raw FormIDs): struct members,
/// conditions and VMAD included, which a record-level null sweep cannot see. Returns the slots nulled.
pub(super) fn null_form_ids_in(
    slot: &mut NativePluginSlot,
    referrers: &HashSet<u32>,
    form_ids: &HashSet<u32>,
) -> Result<usize, String> {
    let schema = schema_for_edit(slot)?;
    let mut count = 0;
    let mut rewrite = |raw: u32| form_ids.contains(&raw).then(|| { count += 1; 0 });
    let mut stack: Vec<&mut Vec<ParsedItem>> = vec![&mut slot.parsed.root_items];
    while let Some(items) = stack.pop() {
        for item in items.iter_mut() {
            match item {
                ParsedItem::Group(group) => stack.push(&mut group.children),
                ParsedItem::Record(record) if referrers.contains(&record.form_id) => {
                    // The rewrite drops a changed record's raw payload, so a lazily held body is materialized first.
                    if record.subrecords.is_empty() {
                        record.subrecords = effective_subrecords_for_record(record).into_owned();
                    }
                    rewrite_items(std::slice::from_mut(item), schema.as_deref(), false, &mut rewrite)?;
                }
                ParsedItem::Record(_) => {}
            }
        }
    }
    Ok(count)
}

/// Copies one raw record (header + payload) into a plugin with a different
/// master list. Every FormID the schema knows about is rewritten; a FormID
/// whose owner is not in `target_masters` + `target_name` is an error, never
/// left pointing at the wrong file.
pub fn remap_record_bytes(
    raw: &[u8],
    game: &str,
    source_masters: &[String],
    source_name: &str,
    target_masters: &[String],
    target_name: &str,
) -> Result<Vec<u8>, String> {
    let schema = compiled_schema_for_game_str(game)?;
    let header_size = detect_header_size(raw);
    let data = Bytes::copy_from_slice(raw);
    let (record, _) = parse_record(&data, 0, header_size, true).map_err(|error| error.to_string())?;
    let source_own = source_masters.len();
    let target_own = target_masters.len() as u32;
    let mut missing = BTreeSet::new();
    let mut rewrite = |raw: u32| {
        if raw == 0 || raw == u32::MAX {
            return None;
        }
        let index = (raw >> 24) as usize;
        let owner = if index >= source_own { source_name } else { source_masters[index].as_str() };
        let target = if owner.eq_ignore_ascii_case(target_name) {
            Some(target_own)
        } else {
            target_masters.iter().position(|m| m.eq_ignore_ascii_case(owner)).map(|i| i as u32)
        };
        match target {
            Some(target) => {
                let replacement = (target << 24) | (raw & 0x00FF_FFFF);
                (replacement != raw).then_some(replacement)
            }
            None => {
                missing.insert(owner.to_string());
                None
            }
        }
    };
    let mut items = [ParsedItem::Record(record)];
    rewrite_items(&mut items, Some(&schema), true, &mut rewrite)?;
    if !missing.is_empty() {
        return Err(format!(
            "record references plugins missing from the target master list: {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let [ParsedItem::Record(record)] = items else { unreachable!() };
    record_bytes_from_parsed(&record, header_size).map_err(|error| error.to_string())
}

/// Every FormID the schema finds in one raw record, its own included.
pub fn record_form_ids(raw: &[u8], game: &str) -> Result<Vec<u32>, String> {
    let schema = compiled_schema_for_game_str(game)?;
    let data = Bytes::copy_from_slice(raw);
    let (record, _) = parse_record(&data, 0, detect_header_size(raw), true).map_err(|error| error.to_string())?;
    parsed_record_form_ids(record, Some(&schema), true)
}

/// Every FormID the schema finds in one parsed record (VMAD objects, struct and union members included); with
/// `own`, its own FormID first.
pub fn parsed_record_form_ids(mut record: ParsedRecord, schema: Option<&CompiledSchema>, own: bool) -> Result<Vec<u32>, String> {
    if record.subrecords.is_empty() {
        record.subrecords = effective_subrecords_for_record(&record).into_owned();
    }
    let mut found = Vec::new();
    let mut visit = |raw: u32| {
        if raw != 0 && raw != u32::MAX {
            found.push(raw);
        }
        None
    };
    rewrite_items(&mut [ParsedItem::Record(record)], schema, own, &mut visit)?;
    Ok(found)
}

/// What [`rekey_and_drop`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RekeyReport {
    /// Records that took a new FormID.
    pub rekeyed: usize,
    /// FormIDs rewritten anywhere: record headers, group labels and references.
    pub rewritten: usize,
    /// Records removed: the `drop` set plus everything in the child groups those records own.
    pub dropped: usize,
    /// This plugin's own records that were in a dropped record's child group (a CELL's placed refs, a DIAL's INFOs).
    pub dropped_own_children: Vec<u32>,
}

/// Turns overrides into records of this plugin. Every record and reference whose FormID is a key of `rekey` takes the
/// value (group labels, VMAD, OMOD, struct and condition members included), and a re-keyed record with an EDID takes
/// `editor_ids[new FormID]` when there is one. The `drop` records go away with the CELL/WRLD/DIAL child groups they own.
pub(super) fn rekey_and_drop(
    slot: &mut NativePluginSlot,
    rekey: &HashMap<u32, u32>,
    drop: &HashSet<u32>,
    editor_ids: &HashMap<u32, String>,
) -> Result<RekeyReport, String> {
    let schema = schema_for_edit(slot)?;
    let own_index = slot.parsed.header.masters.len() as u32;
    let mut report = RekeyReport::default();
    let mut items = std::mem::take(&mut slot.parsed.root_items);
    drop_owned(&mut items, drop, own_index, &mut report);
    materialize(&mut items);
    let mut rewritten = 0;
    let mut rewrite = |raw: u32| {
        let replacement = rekey.get(&raw).copied();
        rewritten += usize::from(replacement.is_some());
        replacement
    };
    let result = rewrite_items(&mut items, schema.as_deref(), true, &mut rewrite);
    if result.is_ok() {
        let new_ids: HashSet<u32> = rekey.values().copied().collect();
        rename_editor_ids(&mut items, &new_ids, editor_ids, &mut report.rekeyed);
    }
    slot.parsed.root_items = items;
    result?;
    report.rewritten = rewritten;
    slot.parsed.header.overridden_forms.retain(|raw| !rekey.contains_key(raw) && !drop.contains(raw));
    slot.parsed.header.raw_subrecords.clear();
    Ok(report)
}

/// Every FormID of master `master_index` that a record or group label of the plugin references (records' own
/// FormIDs left out). Needs a fully loaded plugin; materializes lazily decoded records as `rekey_and_drop` does.
pub(super) fn referenced_master_form_ids(slot: &mut NativePluginSlot, master_index: u32) -> Result<HashSet<u32>, String> {
    let schema = schema_for_edit(slot)?;
    let mut items = std::mem::take(&mut slot.parsed.root_items);
    materialize(&mut items);
    let mut found = HashSet::new();
    let mut visit = |raw: u32| {
        if raw >> 24 == master_index && raw & 0x00FF_FFFF != 0 {
            found.insert(raw);
        }
        None
    };
    let result = rewrite_items(&mut items, schema.as_deref(), false, &mut visit);
    slot.parsed.root_items = items;
    result.map(|()| found)
}

fn drop_owned(items: &mut Vec<ParsedItem>, drop: &HashSet<u32>, own_index: u32, report: &mut RekeyReport) {
    let owners: HashSet<u32> = items
        .iter()
        .filter_map(|item| match item {
            ParsedItem::Record(record) if drop.contains(&record.form_id) => Some(record.form_id),
            _ => None,
        })
        .collect();
    let mut removed = Vec::new();
    items.retain(|item| match item {
        ParsedItem::Record(record) if owners.contains(&record.form_id) => {
            removed.push(record.form_id);
            false
        }
        ParsedItem::Group(group)
            if matches!(group.group_type, 1 | 6 | 7) && owners.contains(&u32::from_le_bytes(group.label)) =>
        {
            collect_records(&group.children, &mut removed);
            false
        }
        _ => true,
    });
    report.dropped += removed.len();
    report
        .dropped_own_children
        .extend(removed.into_iter().filter(|raw| (raw >> 24) >= own_index && !owners.contains(raw)));
    for item in items.iter_mut() {
        if let ParsedItem::Group(group) = item {
            drop_owned(&mut group.children, drop, own_index, report);
        }
    }
}

fn collect_records(items: &[ParsedItem], out: &mut Vec<u32>) {
    for item in items {
        match item {
            ParsedItem::Record(record) => out.push(record.form_id),
            ParsedItem::Group(group) => collect_records(&group.children, out),
        }
    }
}

fn materialize(items: &mut [ParsedItem]) {
    for item in items {
        match item {
            ParsedItem::Group(group) => materialize(&mut group.children),
            ParsedItem::Record(record) if record.subrecords.is_empty() && record.raw_payload.is_some() => {
                record.subrecords = effective_subrecords_for_record(record).into_owned();
            }
            ParsedItem::Record(_) => {}
        }
    }
}

fn rename_editor_ids(items: &mut [ParsedItem], ids: &HashSet<u32>, names: &HashMap<u32, String>, count: &mut usize) {
    for item in items {
        match item {
            ParsedItem::Group(group) => rename_editor_ids(&mut group.children, ids, names, count),
            ParsedItem::Record(record) if ids.contains(&record.form_id) => {
                *count += 1;
                if let (Some(name), Some(edid)) =
                    (names.get(&record.form_id), record.subrecords.iter_mut().find(|sub| sub.signature == "EDID"))
                {
                    edid.data = Bytes::from([name.as_bytes(), b"\0"].concat());
                    record.raw_payload = None;
                }
            }
            ParsedItem::Record(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_template_follows_its_keywords_includes_and_formid_properties() {
        const OLD: u32 = 0x0000_1234;
        const NEW: u32 = 0x0100_0901;
        let template = |id: u32| {
            let mut data = [1_u32.to_le_bytes(), 2_u32.to_le_bytes(), [0; 4], [0, 0, 0, 1]].concat();
            data.extend(id.to_le_bytes());
            data.extend([0; 2]);
            data.extend(id.to_le_bytes());
            data.extend([0; 3]);
            for (kind, value) in [(4_u8, id), (1, OLD)] {
                let mut property = [0; 24];
                property[0] = kind;
                property[12..16].copy_from_slice(&value.to_le_bytes());
                data.extend(property);
            }
            data
        };
        let mut rewrite = |raw| (raw == OLD).then_some(NEW);
        assert_eq!(rewrite_template(&template(OLD), &mut rewrite).unwrap(), Some(template(NEW)));
        assert_eq!(rewrite_template(&template(NEW), &mut rewrite).unwrap(), None);
        assert!(rewrite_template(&template(OLD)[1..], &mut rewrite).is_err());
    }
}
