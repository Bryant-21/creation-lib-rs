use super::*;

pub(crate) fn record_as_authoring_value(
    record: &ParsedRecord,
    plugin: &ParsedPlugin,
    strings: &LocalizedStringsState,
) -> serde_json::Value {
    serialize_record_payload_to_json(record, plugin, strings)
}

pub(crate) fn authoring_value_to_record(
    value: &serde_json::Value,
    context: &mut NativeImportContext,
) -> EspResult<ParsedRecord> {
    let payload = json_object(value, "authoring record")?;
    parse_record_from_json_compact_native(payload, context)
}
