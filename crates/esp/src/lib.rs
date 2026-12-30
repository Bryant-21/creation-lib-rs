
//! ESP authoring core.
//!
//! Serde YAML/JSON API, the same text `modkit esp` writes:
//! - [`export::export_plugin_to_dir`]: plugin -> authoring dir (`plugin.yaml`, `records/<SIG>/*.yaml`).
//! - [`export::export_record`]: one record -> `serde_json::Value`; [`export::value_to_text`] renders it.
//! - [`import::import_dir_to_plugin`]: authoring dir -> plugin file on disk.
//! - [`import::text_to_value`], [`export::export_plugin_text`] / [`import::import_plugin_text`]:
//!   whole-plugin single-file payloads (lossless / compact).
//!
//! Everything else lives under [`plugin_runtime`].

// mimalloc replaces the process-wide allocator: the Windows default heap serializes parallel allocation, which made
// the rayon pass in `build_refs_section` slower than sequential. Profiling builds can opt into DHAT instead.
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

#[cfg(all(not(feature = "dhat-heap"), feature = "mimalloc-allocator"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// mimalloc keeps freed pages in its segment cache, so a phase that drops gigabytes shows no RSS fall until they are
// decommitted. `mi_collect(true)` forces that; conversion phase boundaries call it via `trim_allocator_native`.
// No-op unless mimalloc is the live allocator.
#[cfg(all(not(feature = "dhat-heap"), feature = "mimalloc-allocator"))]
pub fn trim_allocator() {
    // SAFETY: mi_collect has no preconditions; it walks the active mimalloc heap and decommits cached pages, and may be
    // called any time from any thread.
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
}

#[cfg(not(all(not(feature = "dhat-heap"), feature = "mimalloc-allocator")))]
pub fn trim_allocator() {}

#[cfg(feature = "dhat-heap")]
use std::sync::Mutex;

#[cfg(feature = "dhat-heap")]
static DHAT_PROFILER: Mutex<Option<dhat::Profiler>> = Mutex::new(None);

#[path = "conflicts.rs"]
pub mod conflicts;
pub mod error;
pub mod export;
pub mod import;
use error::{EspError, EspResult};
pub mod formkey_ops;
pub mod land;
pub mod nvnm;
pub mod plugin_runtime;
pub mod previs_merge;
mod record_cursor;
pub use esp_schema as schema_registry;
pub mod topology_audit;
#[path = "validate.rs"]
pub mod validate;
mod validate_links;
mod validate_refs;
mod validate_walker;
pub mod voice_reference;
pub mod xcri;
pub mod catalog_source;
pub mod editor;
pub mod languages;
mod master_dates;
pub mod mod_authoring;
pub mod plugin_api;
pub mod record_types;
pub mod record_view;
pub mod schema_meta;
pub mod topology_report;

pub use previs_merge::{RECORD_FLAG_NO_PREVIS, cell_subrecord_rank, upsert_ordered_subrecord};
pub use record_view::{FormRef, RecordView, SubrecordView, encode_form_ref, inspection_records, normalize_form_id};

pub(crate) fn default_job_count() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(8)
        .clamp(1, 8)
}

#[derive(Clone)]
pub enum FieldCodec {
    Bytes,
    ZString,
    LenString8,
    LenString16,
    LenString32,
    LString,
    Int8,
    Uint8,
    Int16,
    Uint16,
    Int32,
    Uint32,
    FormId,
    Float32,
    Int64,
    Uint64,
    FormIdArray,
    FixedString(usize),
}

#[derive(Clone)]
pub enum ConditionValue {
    Int(i128),
    Float(f64),
    Str(String),
    Bool(bool),
}

#[derive(Clone)]
pub struct Condition {
    field: String,
    operator: String,
    value: Option<ConditionValue>,
    values: Vec<ConditionValue>,
}

#[derive(Clone)]
pub struct Segment {
    name: String,
    codec: FieldCodec,
    offset: usize,
    size: usize,
    nested_spec: Option<Box<DecodeSpec>>,
    /// Conditions that must match the decode context for this segment to be present; empty means always present.
    /// For `wbFromVersion`-style fields whose presence depends on `record_form_version` (e.g. the ARMO/WEAP DAMA
    /// curve-table tail from form_version 152).
    presence_conditions: Vec<Condition>,
}

#[derive(Clone)]
pub struct TailSegment {
    name: String,
    offset: usize,
    /// Codec for the trailing bytes: ``"bytes"`` (default) emits hex; the JSON-side decoder also honours ``"zstring"``,
    /// ``"lstring"`` and ``"lenstring8/16/32"`` for structs whose last field is a variable-length string outside the
    /// fixed ``struct:tokens`` codec (e.g. STAG.TNAM = ``struct:I`` formid + trailing zstring action).
    kind: String,
}

#[derive(Clone)]
pub struct Variant {
    name: String,
    spec: Box<DecodeSpec>,
    conditions: Vec<Condition>,
}

#[derive(Clone)]
pub enum DecodeSpec {
    Empty {
        empty_fields: Vec<String>,
    },
    Scalar {
        codec: FieldCodec,
    },
    Struct {
        row_size: usize,
        segments: Vec<Segment>,
        tail_segment: Option<TailSegment>,
        // Accept data shorter than row_size and decode only the segments that fit. The caller uses
        // `kind=parsed_with_raw_fallback` so the encoder falls back to raw_hex when re-encoding the partial value would
        // change the length. For variable-length xEdit structs (e.g. CSTY.CSME / CSTY.CSLR with `nil, MinSize`).
        parse_partial: bool,
    },
    ArrayStruct {
        row_size: usize,
        segments: Vec<Segment>,
    },
    Union {
        variants: Vec<Variant>,
    },
    // Variable-offset struct whose segments vary in byte length (interleaved scalars, length-prefixed arrays, nested
    // structs, sibling-discriminated unions), for layouts a fixed `struct:tokens` codec can't express (NAVI, RACE, WTHR).
    VariableStruct {
        segments: Vec<VarSegment>,
        parse_partial: bool,
    },
}

#[derive(Clone)]
pub struct VarUnionVariant {
    name: String,
    spec: DecodeSpec,
    // (field, test) pairs that must all hold; fields name earlier siblings or decode context.
    conditions: Vec<(String, SelectorCondition)>,
}

#[derive(Clone)]
pub enum VarSegment {
    Scalar {
        name: String,
        codec: FieldCodec,
        presence_conditions: Vec<Condition>,
    },
    VariableString {
        name: String,
        codec: FieldCodec,
        presence_conditions: Vec<Condition>,
    },
    Array {
        name: String,
        count_codec: FieldCodec,
        element_spec: Box<DecodeSpec>,
        element_size: Option<usize>,
        presence_conditions: Vec<Condition>,
    },
    NestedStruct {
        name: String,
        spec: Box<DecodeSpec>,
        presence_conditions: Vec<Condition>,
    },
    Union {
        name: String,
        variants: Vec<VarUnionVariant>,
        presence_conditions: Vec<Condition>,
    },
    UnsupportedConditional {
        name: String,
        presence_conditions: Vec<Condition>,
    },
}

#[derive(Clone)]
enum SelectorCondition {
    Equals(ConditionValue),
    NotEquals(ConditionValue),
    LessThan(ConditionValue),
    LessThanOrEqual(ConditionValue),
    GreaterThan(ConditionValue),
    GreaterThanOrEqual(ConditionValue),
    BitSet(i128),
    BitUnset(i128),
    In(Vec<ConditionValue>),
    NotIn(Vec<ConditionValue>),
}

impl VarSegment {
    fn name(&self) -> &str {
        match self {
            VarSegment::Scalar { name, .. }
            | VarSegment::VariableString { name, .. }
            | VarSegment::Array { name, .. }
            | VarSegment::NestedStruct { name, .. }
            | VarSegment::Union { name, .. }
            | VarSegment::UnsupportedConditional { name, .. } => name.as_str(),
        }
    }

    fn presence_conditions(&self) -> &[Condition] {
        match self {
            VarSegment::Scalar {
                presence_conditions,
                ..
            }
            | VarSegment::VariableString {
                presence_conditions,
                ..
            }
            | VarSegment::Array {
                presence_conditions,
                ..
            }
            | VarSegment::NestedStruct {
                presence_conditions,
                ..
            }
            | VarSegment::Union {
                presence_conditions,
                ..
            }
            | VarSegment::UnsupportedConditional {
                presence_conditions,
                ..
            } => presence_conditions.as_slice(),
        }
    }
}

pub fn supported_games() -> Vec<&'static str> {
    schema_registry::supported_games()
}

/// The canonical FO76->FO4 custom map-marker icon table:
/// `(fo76_type, fo4_custom_byte, fo76_source_symbol, fo4_export_symbol)`. One source of truth for the schema enum,
/// the SWF marker-injection build and the F4SE hook. The source symbol names the art in FO76's
/// `mapmarkerlibrary.swf`; the export is the (possibly renamed) SymbolClass export to inject under in FO4 (it
/// differs only where it would collide with a stock FO4 export, see `FO4_MARKER_EXPORT_OVERRIDES`).
pub fn fo76_custom_marker_icons() -> Vec<(u16, u8, String, String)> {
    plugin_runtime::FO76_CUSTOM_ICONS
        .iter()
        .map(|&(src, fo4, symbol)| {
            let export = plugin_runtime::fo4_marker_export_name(fo4, symbol);
            (src, fo4, symbol.to_string(), export.to_string())
        })
        .collect()
}

pub fn schema_json_for_game(game: &str) -> EspResult<&'static str> {
    schema_registry::schema_json_for_game(game).ok_or_else(|| {
        let supported = schema_registry::supported_games().join(", ");
        EspError::value(format!(
            "unsupported game '{game}'. supported games: {supported}"
        ))
    })
}

pub fn schema_field_layout(
    game: &str, record_signature: &str, subrecord_signature: &str, form_version: Option<u16>,
) -> EspResult<String> {
    let schema = plugin_runtime::compiled_schema_for_game(game)?;
    let record = schema.records.get(record_signature)
        .ok_or_else(|| EspError::value(format!("Unknown record signature: {record_signature}")))?;
    let definitions: Vec<_> = record.subrecords.iter().filter(|sub| sub.id == subrecord_signature).collect();
    let sub = definitions.first()
        .ok_or_else(|| EspError::value(format!("Unknown subrecord: {record_signature}.{subrecord_signature}")))?;
    let fields: Vec<_> = schema.struct_field_layout_versioned(record_signature, subrecord_signature, form_version)
        .iter().map(|field| serde_json::json!({
            "path": field.field_path, "offset": field.offset, "width": field.width,
            "enum": field.enum_ref, "formlink_targets": field.formlink_targets,
            "null_allowed": field.null_allowed,
        })).collect();
    Ok(serde_json::json!({
        "game": game, "record": record_signature, "subrecord": subrecord_signature,
        "form_version": form_version, "codec": sub.codec, "scope": sub.scope_id,
        "definition_count": definitions.len(), "layout_available": !fields.is_empty(), "fields": fields,
        "limitations": "Fixed schema layout only; variable-length/custom payloads have no static offsets. Repeated signatures use the first schema scope. Specify form_version for versioned fields.",
    }).to_string())
}

#[cfg(feature = "dhat-heap")]
pub fn dhat_heap_start_native(output_path: Option<String>) -> EspResult<bool> {
    let mut guard = DHAT_PROFILER
        .lock()
        .map_err(|_| EspError::runtime("DHAT profiler lock poisoned"))?;
    if guard.is_some() {
        return Ok(false);
    }
    let builder = dhat::Profiler::builder();
    *guard = Some(match output_path {
        Some(path) if !path.is_empty() => builder.file_name(path).build(),
        _ => builder.build(),
    });
    Ok(true)
}

#[cfg(not(feature = "dhat-heap"))]
pub fn dhat_heap_start_native(_output_path: Option<String>) -> EspResult<bool> {
    Err(EspError::runtime(
        "esp_authoring_core was not built with the dhat-heap feature",
    ))
}

#[cfg(feature = "dhat-heap")]
pub fn dhat_heap_stop_native() -> EspResult<bool> {
    let mut guard = DHAT_PROFILER
        .lock()
        .map_err(|_| EspError::runtime("DHAT profiler lock poisoned"))?;
    Ok(guard.take().is_some())
}

#[cfg(not(feature = "dhat-heap"))]
pub fn dhat_heap_stop_native() -> EspResult<bool> {
    Err(EspError::runtime(
        "esp_authoring_core was not built with the dhat-heap feature",
    ))
}

/// Parses an NVNM payload; errors on any parse failure, including trailing residue past the structured tail, so
/// tests can check that emitted NVNM is byte-exact.
pub fn parse_nvnm(data: &[u8]) -> EspResult<()> {
    crate::nvnm::parse_nvnm(data)
        .map(|_| ())
        .map_err(|err| EspError::value(err.to_string()))
}
