//! Schema-driven field model for the ESP editor (port of `creation_lib.esp.editor.fields`).
//!
//! Subrecord bytes decode into typed [`Field`]s using the embedded schema; unknown signatures and
//! failed codecs fall back to raw bytes. Struct/array layouts are Python `struct` format strings
//! (`"<iBf"`), kept as strings because the golden fields expose them verbatim.

use crate::error::EspResult;
use crate::record_view::RecordView;
use crate::schema_meta::get_schema;
use crate::schema_meta::model::{EnumDef, FieldSpec, SubrecordSpec};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Bytes,
    String,
    LString,
    Int,
    Float,
    FormId,
    Enum,
    FlagSet,
    Struct,
    Array,
    Empty,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bytes => "bytes",
            Self::String => "string",
            Self::LString => "lstring",
            Self::Int => "int",
            Self::Float => "float",
            Self::FormId => "formid",
            Self::Enum => "enum",
            Self::FlagSet => "flagset",
            Self::Struct => "struct",
            Self::Array => "array",
            Self::Empty => "empty",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    None,
    Int(i128),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    List(Vec<FieldValue>),
    Rows(Vec<Vec<Field>>),
}

impl FieldValue {
    fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Int(v) => *v != 0,
            Self::Float(v) => *v != 0.0,
            Self::Text(v) => !v.is_empty(),
            Self::Bytes(v) => !v.is_empty(),
            Self::List(v) => !v.is_empty(),
            Self::Rows(v) => !v.is_empty(),
        }
    }

    /// Python `int(value or 0)`.
    fn int_or_zero(&self) -> i128 {
        match self {
            Self::Int(v) => *v,
            Self::Float(v) => *v as i128,
            _ => 0,
        }
    }

    /// Python `float(value or 0.0)`.
    fn float_or_zero(&self) -> f64 {
        match self {
            Self::Int(v) => *v as f64,
            Self::Float(v) => *v,
            _ => 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub signature: String,
    pub kind: FieldKind,
    pub value: FieldValue,
    pub raw: Vec<u8>,
    pub spec: Option<SubrecordSpec>,
    pub enum_options: Vec<(i64, String)>,
    pub flag_options: Vec<(i64, String)>,
    pub notes: String,
    pub struct_layout: Option<String>,
    pub enum_def: Option<EnumDef>,
    pub formlink_target: Option<String>,
    pub components: Vec<Field>,
    pub rows: Vec<Vec<Field>>,
    pub element_field_specs: Vec<FieldSpec>,
    pub element_layout: Option<String>,
}

impl Field {
    fn new(name: &str, signature: &str, kind: FieldKind, value: FieldValue, raw: &[u8], spec: Option<&SubrecordSpec>) -> Self {
        Self {
            name: name.to_owned(),
            signature: signature.to_owned(),
            kind,
            value,
            raw: raw.to_vec(),
            spec: spec.cloned(),
            enum_options: Vec::new(),
            flag_options: Vec::new(),
            notes: String::new(),
            struct_layout: None,
            enum_def: None,
            formlink_target: None,
            components: Vec::new(),
            rows: Vec::new(),
            element_field_specs: Vec::new(),
            element_layout: None,
        }
    }
}

struct Layout(Vec<(char, usize)>);

fn parse_layout(fmt: &str) -> Option<Layout> {
    let mut chars = fmt.strip_prefix('<')?.chars().filter(|c| !c.is_whitespace()).peekable();
    let mut items = Vec::new();
    while chars.peek().is_some() {
        let mut count: Option<usize> = None;
        while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
            count = Some(count.unwrap_or(0).checked_mul(10)?.checked_add(d as usize)?);
            chars.next();
        }
        let ch = chars.next()?;
        if !"xcbB?hHiIlLqQfds".contains(ch) {
            return None;
        }
        items.push((ch, count.unwrap_or(1)));
    }
    Some(Layout(items))
}

fn item_size(ch: char) -> usize {
    match ch {
        'h' | 'H' => 2,
        'i' | 'I' | 'l' | 'L' | 'f' => 4,
        'q' | 'Q' | 'd' => 8,
        _ => 1,
    }
}

impl Layout {
    fn size(&self) -> usize {
        self.0.iter().map(|&(ch, n)| item_size(ch) * n).sum()
    }

    fn unpack(&self, raw: &[u8]) -> Option<Vec<FieldValue>> {
        if raw.len() < self.size() {
            return None;
        }
        let mut pos = 0;
        let mut out = Vec::new();
        for &(ch, n) in &self.0 {
            if ch == 's' || ch == 'x' {
                if ch == 's' {
                    out.push(FieldValue::Bytes(raw[pos..pos + n].to_vec()));
                }
                pos += n;
                continue;
            }
            for _ in 0..n {
                let size = item_size(ch);
                let b = &raw[pos..pos + size];
                pos += size;
                out.push(match ch {
                    'c' => FieldValue::Bytes(b.to_vec()),
                    'b' => FieldValue::Int(b[0] as i8 as i128),
                    'B' => FieldValue::Int(b[0] as i128),
                    '?' => FieldValue::Int((b[0] != 0) as i128),
                    'h' => FieldValue::Int(i16::from_le_bytes([b[0], b[1]]) as i128),
                    'H' => FieldValue::Int(u16::from_le_bytes([b[0], b[1]]) as i128),
                    'i' | 'l' => FieldValue::Int(i32::from_le_bytes(b.try_into().ok()?) as i128),
                    'I' | 'L' => FieldValue::Int(u32::from_le_bytes(b.try_into().ok()?) as i128),
                    'q' => FieldValue::Int(i64::from_le_bytes(b.try_into().ok()?) as i128),
                    'Q' => FieldValue::Int(u64::from_le_bytes(b.try_into().ok()?) as i128),
                    'f' => FieldValue::Float(f32::from_le_bytes(b.try_into().ok()?) as f64),
                    _ => FieldValue::Float(f64::from_le_bytes(b.try_into().ok()?)),
                });
            }
        }
        Some(out)
    }

    /// `None` on any count, range or type mismatch (Python raises `struct.error`/`TypeError`).
    fn pack(&self, values: &[FieldValue]) -> Option<Vec<u8>> {
        let expected: usize = self.0.iter().map(|&(ch, n)| if ch == 's' { 1 } else if ch == 'x' { 0 } else { n }).sum();
        if values.len() != expected {
            return None;
        }
        let mut vals = values.iter();
        let mut out = Vec::with_capacity(self.size());
        for &(ch, n) in &self.0 {
            match ch {
                'x' => out.extend(std::iter::repeat_n(0, n)),
                's' => {
                    let FieldValue::Bytes(b) = vals.next()? else { return None };
                    out.extend(b.iter().copied().take(n));
                    out.extend(std::iter::repeat_n(0, n.saturating_sub(b.len())));
                }
                _ => {
                    for _ in 0..n {
                        pack_one(ch, vals.next()?, &mut out)?;
                    }
                }
            }
        }
        Some(out)
    }
}

fn pack_one(ch: char, value: &FieldValue, out: &mut Vec<u8>) -> Option<()> {
    match (ch, value) {
        ('c', FieldValue::Bytes(b)) if b.len() == 1 => out.push(b[0]),
        ('?', v) => out.push(v.truthy() as u8),
        ('f', FieldValue::Int(v)) => out.extend((*v as f32).to_le_bytes()),
        ('f', FieldValue::Float(v)) => out.extend((*v as f32).to_le_bytes()),
        ('d', FieldValue::Int(v)) => out.extend((*v as f64).to_le_bytes()),
        ('d', FieldValue::Float(v)) => out.extend(v.to_le_bytes()),
        ('b', FieldValue::Int(v)) => out.extend(i8::try_from(*v).ok()?.to_le_bytes()),
        ('B', FieldValue::Int(v)) => out.extend(u8::try_from(*v).ok()?.to_le_bytes()),
        ('h', FieldValue::Int(v)) => out.extend(i16::try_from(*v).ok()?.to_le_bytes()),
        ('H', FieldValue::Int(v)) => out.extend(u16::try_from(*v).ok()?.to_le_bytes()),
        ('i' | 'l', FieldValue::Int(v)) => out.extend(i32::try_from(*v).ok()?.to_le_bytes()),
        ('I' | 'L', FieldValue::Int(v)) => out.extend(u32::try_from(*v).ok()?.to_le_bytes()),
        ('q', FieldValue::Int(v)) => out.extend(i64::try_from(*v).ok()?.to_le_bytes()),
        ('Q', FieldValue::Int(v)) => out.extend(u64::try_from(*v).ok()?.to_le_bytes()),
        _ => return None,
    }
    Some(())
}

fn unpack(fmt: &str, raw: &[u8]) -> Option<Vec<FieldValue>> {
    parse_layout(fmt)?.unpack(raw)
}

/// Strict Python `struct.pack`: `None` on any count, range or type mismatch.
pub fn pack(fmt: &str, values: &[FieldValue]) -> Option<Vec<u8>> {
    parse_layout(fmt)?.pack(values)
}

/// `(kind, struct format char)` for the scalar numeric type names the schema uses.
pub fn numeric_kind(name: &str) -> Option<(FieldKind, char)> {
    Some(match name {
        "int8" | "i8" => (FieldKind::Int, 'b'),
        "uint8" | "u8" => (FieldKind::Int, 'B'),
        "int16" | "i16" => (FieldKind::Int, 'h'),
        "uint16" | "u16" => (FieldKind::Int, 'H'),
        "int32" | "i32" => (FieldKind::Int, 'i'),
        "uint32" | "u32" => (FieldKind::Int, 'I'),
        "int64" | "i64" => (FieldKind::Int, 'q'),
        "uint64" | "u64" => (FieldKind::Int, 'Q'),
        "float32" | "f32" | "float" => (FieldKind::Float, 'f'),
        "float64" | "f64" => (FieldKind::Float, 'd'),
        "formid" | "form_id" => (FieldKind::FormId, 'I'),
        _ => return None,
    })
}

/// Python `struct.calcsize`; `None` for an unsupported format.
pub fn layout_size(fmt: &str) -> Option<usize> {
    parse_layout(fmt).map(|l| l.size())
}

fn decode_simple(raw: &[u8], ch: char) -> FieldValue {
    unpack(&format!("<{ch}"), raw).and_then(|mut v| v.pop()).unwrap_or(FieldValue::None)
}

const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD,
    0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
];

pub fn cp1252_decode(raw: &[u8]) -> String {
    raw.iter()
        .map(|&b| match b {
            0x80..=0x9F => char::from_u32(CP1252_HIGH[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}'),
            _ => b as char,
        })
        .collect()
}

/// Lossy: unmappable characters become `?`.
pub fn cp1252_encode(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c as u32 {
            0..=0x7F | 0xA0..=0xFF => c as u8,
            cp => CP1252_HIGH.iter().position(|&h| h as u32 == cp && h != 0xFFFD).map_or(b'?', |i| 0x80 + i as u8),
        })
        .collect()
}

fn decode_cstring(raw: &[u8]) -> String {
    cp1252_decode(raw.strip_suffix(&[0]).unwrap_or(raw))
}

fn parse_prefixed_layout(codec: &str, prefix: &str) -> Option<String> {
    let chars: String = codec.strip_prefix(prefix)?.chars().filter(|&c| c != ',' && c != ' ').collect();
    (!chars.is_empty()).then(|| format!("<{chars}"))
}

pub fn parse_struct_codec(codec: &str) -> Option<String> {
    parse_prefixed_layout(codec, "struct:")
}

pub fn parse_array_struct_codec(codec: &str) -> Option<String> {
    parse_prefixed_layout(codec, "array_struct:")
}

pub fn parse_fixed_string_codec(codec: &str) -> Option<usize> {
    codec.strip_prefix("fixed_string:")?.parse().ok()
}

fn layout_from_fieldspecs(specs: &[FieldSpec]) -> Option<String> {
    let parts: Option<String> = specs.iter().map(|fs| numeric_kind(&fs.kind).map(|(_, ch)| ch)).collect();
    parts.filter(|p| !p.is_empty()).map(|p| format!("<{p}"))
}

pub fn decode_bytes(raw: &[u8]) -> Vec<u8> {
    raw.to_vec()
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text.chars().filter(|c| *c != ':' && !c.is_ascii_whitespace()).collect();
    hex::decode(cleaned).ok()
}

/// Accepts raw bytes or a hex string (`"00 ff:10"`); non-hex text falls back to cp1252.
pub fn encode_bytes(value: &FieldValue) -> Vec<u8> {
    match value {
        FieldValue::Bytes(b) => b.clone(),
        FieldValue::Text(t) => parse_hex(t).unwrap_or_else(|| cp1252_encode(t)),
        _ => Vec::new(),
    }
}

pub fn decode_struct(raw: &[u8], layout: Option<&str>) -> FieldValue {
    layout.and_then(|l| unpack(l, raw)).map_or_else(|| FieldValue::Bytes(decode_bytes(raw)), FieldValue::List)
}

pub fn encode_struct(values: &FieldValue, layout: Option<&str>) -> Vec<u8> {
    match (layout, values) {
        (None, _) | (_, FieldValue::Bytes(_) | FieldValue::Text(_)) => encode_bytes(values),
        (Some(l), FieldValue::List(items)) => pack(l, items).unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub fn decode_array(raw: &[u8], element_layout: Option<&str>) -> FieldValue {
    let as_bytes = || FieldValue::Bytes(decode_bytes(raw));
    let Some(layout) = element_layout.and_then(parse_layout) else { return as_bytes() };
    let size = layout.size();
    if size == 0 || raw.is_empty() {
        return as_bytes();
    }
    FieldValue::List(
        raw.chunks_exact(size)
            .map(|chunk| match layout.unpack(chunk) {
                Some(mut v) if v.len() == 1 => v.remove(0),
                Some(v) => FieldValue::List(v),
                None => FieldValue::Bytes(chunk.to_vec()),
            })
            .collect(),
    )
}

pub fn encode_array(values: &FieldValue, element_layout: Option<&str>) -> Vec<u8> {
    let Some(layout) = element_layout else { return encode_bytes(values) };
    match values {
        FieldValue::Bytes(_) | FieldValue::Text(_) => encode_bytes(values),
        FieldValue::List(items) => {
            let parsed = parse_layout(layout);
            items
                .iter()
                .filter_map(|item| {
                    let one = std::slice::from_ref(item);
                    let args = if let FieldValue::List(row) = item { row.as_slice() } else { one };
                    parsed.as_ref()?.pack(args)
                })
                .flatten()
                .collect()
        }
        _ => Vec::new(),
    }
}

type Enums = BTreeMap<String, EnumDef>;

fn enum_for<'a>(reference: Option<&str>, enums: &'a Enums) -> Option<&'a EnumDef> {
    reference.filter(|r| !r.is_empty()).and_then(|r| enums.get(r))
}

fn number_to_i64(n: &serde_json::Number) -> i64 {
    n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)).unwrap_or(0)
}

/// `(value, label)` pairs for ENUM combo boxes: labels, else the value tokens.
pub fn enum_options(def: &EnumDef) -> Vec<(i64, String)> {
    let rows = if def.labels.is_empty() { &def.values } else { &def.labels };
    rows.iter().map(|(v, t)| (number_to_i64(v), t.clone())).collect()
}

fn is_flags(def: &EnumDef) -> bool {
    def.storage_kind.eq_ignore_ascii_case("flags")
}

fn first_non_empty<'a>(a: &'a Option<String>, b: Option<&'a Option<String>>) -> Option<&'a str> {
    a.as_deref().filter(|s| !s.is_empty()).or_else(|| b?.as_deref().filter(|s| !s.is_empty()))
}

fn enum_field(base: Field, def: &EnumDef) -> Field {
    if is_flags(def) {
        Field { kind: FieldKind::FlagSet, enum_def: Some(def.clone()), flag_options: enum_options(def), ..base }
    } else {
        Field { kind: FieldKind::Enum, enum_def: Some(def.clone()), enum_options: enum_options(def), ..base }
    }
}

fn build_component(fs: &FieldSpec, value: &FieldValue, enums: &Enums) -> Field {
    let label = fs.authoring_label.as_deref().filter(|l| !l.is_empty()).unwrap_or(&fs.name);
    let make = |kind, value| Field::new(label, &fs.name, kind, value, &[], None);
    let formlink = fs.formlink_target.as_deref().filter(|s| !s.is_empty());

    if formlink.is_some() || matches!(fs.kind.as_str(), "formid" | "form_id") {
        return Field { formlink_target: formlink.map(str::to_owned), ..make(FieldKind::FormId, FieldValue::Int(value.int_or_zero())) };
    }
    if let Some(def) = enum_for(fs.enum_ref.as_deref(), enums) {
        return enum_field(make(FieldKind::Enum, FieldValue::Int(value.int_or_zero())), def);
    }
    if let Some((kind, _)) = numeric_kind(&fs.kind) {
        let cast = if kind == FieldKind::Float { FieldValue::Float(value.float_or_zero()) } else { FieldValue::Int(value.int_or_zero()) };
        return make(kind, cast);
    }
    let raw = if let FieldValue::Bytes(b) = value { b.clone() } else { Vec::new() };
    Field { raw: raw.clone(), ..make(FieldKind::Bytes, FieldValue::Bytes(raw)) }
}

fn placeholder(index: usize, value: &FieldValue) -> Field {
    let kind = if matches!(value, FieldValue::Int(_)) { FieldKind::Int } else { FieldKind::Float };
    Field::new(&format!("value[{index}]"), &format!("_{index}"), kind, value.clone(), &[], None)
}

fn build_row(specs: &[FieldSpec], values: &[FieldValue], enums: &Enums) -> Vec<Field> {
    let mut row: Vec<Field> = specs.iter().zip(values).map(|(fs, v)| build_component(fs, v, enums)).collect();
    row.extend((specs.len()..values.len()).map(|i| placeholder(i, &values[i])));
    row
}

fn bytes_field(name: &str, signature: &str, raw: &[u8], spec: &SubrecordSpec) -> Field {
    Field::new(name, signature, FieldKind::Bytes, FieldValue::Bytes(raw.to_vec()), raw, Some(spec))
}

// `notes` stays empty everywhere: the embedded schema has no `notes` (see schema_meta::model).
fn build_field(signature: &str, raw: &[u8], spec: Option<&SubrecordSpec>, is_localized: bool, enums: &Enums) -> Field {
    let name = spec.and_then(|s| s.display_label.as_deref()).filter(|l| !l.is_empty()).unwrap_or(signature);
    let Some(spec) = spec else {
        return Field::new(name, signature, FieldKind::Bytes, FieldValue::Bytes(raw.to_vec()), raw, None);
    };
    let make = |kind, value| Field::new(name, signature, kind, value, raw, Some(spec));

    let codec = spec.codec.as_deref().unwrap_or("");
    let codec_lc = codec.to_lowercase();
    let scalar_spec = spec.fields.as_deref().filter(|f| f.len() == 1).map(|f| &f[0]);
    let sub_enum = enum_for(first_non_empty(&spec.enum_ref, scalar_spec.map(|s| &s.enum_ref)), enums);
    let sub_formlink = first_non_empty(&spec.formlink_target, scalar_spec.map(|s| &s.formlink_target));

    if let Some(target) = sub_formlink.filter(|_| matches!(codec_lc.as_str(), "formid" | "form_id" | "uint32" | "u32" | "")) {
        return Field { formlink_target: Some(target.to_owned()), ..make(FieldKind::FormId, decode_simple(raw, 'I')) };
    }
    if codec_lc == "empty" || raw.is_empty() {
        return make(FieldKind::Empty, FieldValue::Bytes(Vec::new()));
    }

    if let Some((kind, ch)) = numeric_kind(&codec_lc) {
        let value = decode_simple(raw, ch);
        let int = FieldValue::Int(value.int_or_zero());
        if let Some(def) = sub_enum {
            return enum_field(make(FieldKind::Enum, int), def);
        }
        if let Some(rows) = spec.enum_rows.as_ref().filter(|r| !r.is_empty()) {
            return Field { enum_options: rows.clone(), ..make(FieldKind::Enum, int) };
        }
        if let Some(rows) = spec.flags.as_ref().filter(|r| !r.is_empty()) {
            return Field { flag_options: rows.clone(), ..make(FieldKind::FlagSet, int) };
        }
        return make(kind, value);
    }

    if matches!(codec_lc.as_str(), "cstring" | "zstring" | "string") {
        return make(FieldKind::String, FieldValue::Text(decode_cstring(raw)));
    }
    if let Some(len) = parse_fixed_string_codec(&codec_lc) {
        let head = &raw[..len.min(raw.len())];
        let end = head.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        return make(FieldKind::String, FieldValue::Text(cp1252_decode(&head[..end])));
    }
    if codec_lc == "lenstring16" {
        let text = if raw.len() >= 2 {
            let len = u16::from_le_bytes([raw[0], raw[1]]) as usize;
            cp1252_decode(&raw[2..(2 + len).min(raw.len())])
        } else {
            String::new()
        };
        return make(FieldKind::String, FieldValue::Text(text));
    }
    if codec_lc == "lstring" {
        return if is_localized {
            make(FieldKind::LString, decode_simple(raw, 'I'))
        } else {
            make(FieldKind::String, FieldValue::Text(decode_cstring(raw)))
        };
    }

    let field_specs = spec.fields.as_deref().unwrap_or(&[]);
    let mut struct_layout = parse_struct_codec(codec);
    if struct_layout.is_none()
        && !(codec_lc.starts_with("array_struct:") || codec_lc.starts_with("row_array") || codec_lc.starts_with("formid_array"))
        && spec.array.is_none()
        && field_specs.len() > 1
    {
        struct_layout = layout_from_fieldspecs(field_specs);
    }
    // shortcut: Python raises on an unparsable struct layout (e.g. `struct:lenstring32,B`); this
    // falls through to the generic bytes view instead of failing the whole record.
    if let Some((layout, text)) = struct_layout.as_deref().and_then(|t| Some((parse_layout(t)?, t)))
        && let Some(values) = layout.unpack(raw)
    {
        return Field {
            struct_layout: Some(text.to_owned()),
            components: build_row(field_specs, &values, enums),
            ..make(FieldKind::Struct, FieldValue::List(values))
        };
    }

    let mut element_layout = parse_array_struct_codec(codec);
    if element_layout.is_none() && codec_lc == "formid_array" {
        element_layout = Some("<I".to_owned());
    }
    if element_layout.is_none() && codec_lc == "row_array" && !field_specs.is_empty() {
        element_layout = layout_from_fieldspecs(field_specs);
    }
    if element_layout.is_none() {
        let element_codec = spec.array.as_ref().and_then(|a| a.element_codec.as_deref()).unwrap_or("");
        let chars: String = element_codec.chars().filter(|&c| c != ',' && c != ' ').collect();
        if !chars.is_empty() {
            element_layout = Some(format!("<{chars}"));
        }
    }
    if let Some(element_layout) = element_layout {
        return build_array_field(name, signature, raw, spec, element_layout, enums);
    }

    bytes_field(name, signature, raw, spec)
}

fn build_array_field(name: &str, signature: &str, raw: &[u8], spec: &SubrecordSpec, element_layout: String, enums: &Enums) -> Field {
    let field_specs = spec.fields.as_deref().unwrap_or(&[]);
    let Some(layout) = parse_layout(&element_layout).filter(|l| l.size() > 0) else {
        return bytes_field(name, signature, raw, spec);
    };
    let rows: Vec<Vec<Field>> = raw
        .chunks_exact(layout.size())
        .map_while(|chunk| layout.unpack(chunk))
        .map(|values| build_row(field_specs, &values, enums))
        .collect();
    Field {
        struct_layout: Some(element_layout.clone()),
        element_layout: Some(element_layout),
        element_field_specs: field_specs.to_vec(),
        rows: rows.clone(),
        ..Field::new(name, signature, FieldKind::Array, FieldValue::Rows(rows), raw, Some(spec))
    }
}

/// A fresh default-zero row for an ARRAY field ("Add" in the array widget).
pub fn make_array_row(field: &Field, game: &str) -> EspResult<Vec<Field>> {
    let schema = get_schema(game)?;
    Ok(field.element_field_specs.iter().map(|fs| build_component(fs, &FieldValue::Int(0), &schema.enums)).collect())
}

pub fn clone_array_row(row: &[Field]) -> Vec<Field> {
    row.to_vec()
}

pub fn decode_record(record: &RecordView, game: &str, is_localized: bool) -> EspResult<Vec<Field>> {
    let schema = get_schema(game)?;
    let record_spec = schema.record(&record.signature);
    Ok(record
        .subrecords
        .iter()
        .map(|sub| {
            let spec = record_spec.and_then(|r| r.subrecords.iter().rev().find(|s| s.sig == sub.signature));
            build_field(&sub.signature, &sub.data, spec, is_localized, &schema.enums)
        })
        .collect())
}

fn component_value(comp: &Field) -> FieldValue {
    match comp.kind {
        FieldKind::Int | FieldKind::FormId | FieldKind::Enum | FieldKind::FlagSet => FieldValue::Int(comp.value.int_or_zero()),
        FieldKind::Float => FieldValue::Float(comp.value.float_or_zero()),
        FieldKind::Bytes if !comp.value.truthy() => FieldValue::Int(0),
        _ => comp.value.clone(),
    }
}

fn pack_components(layout: Option<&str>, components: &[Field]) -> Option<Vec<u8>> {
    let values: Vec<FieldValue> = components.iter().map(component_value).collect();
    pack(layout?, &values)
}

fn scalar_format(codec: &str, default: char) -> char {
    numeric_kind(codec).map_or(default, |(_, ch)| ch)
}

/// Re-encode an edited `Field`. STRUCT/ARRAY use the field's own components/rows; `value` is the
/// fallback (tuple/list) for those and the source for scalars.
pub fn encode_field(field: &Field, value: &FieldValue) -> Vec<u8> {
    let codec = field.spec.as_ref().and_then(|s| s.codec.as_deref()).unwrap_or("").to_lowercase();
    let raw = || field.raw.clone();

    match field.kind {
        FieldKind::Int | FieldKind::FormId | FieldKind::Enum | FieldKind::LString => {
            let ch = if field.kind == FieldKind::FormId { 'I' } else { scalar_format(&codec, 'I') };
            pack(&format!("<{ch}"), &[FieldValue::Int(value.int_or_zero())]).unwrap_or_else(raw)
        }
        FieldKind::FlagSet => {
            let ch = scalar_format(&codec, 'I');
            let masked = value.int_or_zero() & 0xFFFF_FFFF_FFFF_FFFF;
            pack(&format!("<{ch}"), &[FieldValue::Int(masked)]).unwrap_or_else(raw)
        }
        FieldKind::Float => pack("<f", &[FieldValue::Float(value.float_or_zero())]).unwrap_or_else(raw),
        FieldKind::String => {
            let text = if let FieldValue::Text(t) = value { t.as_str() } else { "" };
            let payload = cp1252_encode(text);
            if codec == "lenstring16" {
                let mut out = (payload.len() as u16).to_le_bytes().to_vec();
                out.extend(payload);
                out
            } else if let Some(len) = parse_fixed_string_codec(&codec) {
                let mut out: Vec<u8> = payload.into_iter().take(len).collect();
                out.resize(len, 0);
                out
            } else {
                let mut out = payload;
                out.push(0);
                out
            }
        }
        FieldKind::Empty => Vec::new(),
        FieldKind::Bytes => encode_bytes(value),
        FieldKind::Struct => {
            if !field.components.is_empty()
                && let Some(packed) = pack_components(field.struct_layout.as_deref(), &field.components)
            {
                return packed;
            }
            encode_struct(value, field.struct_layout.as_deref())
        }
        FieldKind::Array => {
            if !field.rows.is_empty() && field.element_layout.is_some() {
                return field.rows.iter().filter_map(|row| pack_components(field.element_layout.as_deref(), row)).flatten().collect();
            }
            encode_array(value, field.struct_layout.as_deref())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_roundtrip_and_short_input() {
        let values = unpack("<if", &[10, 0, 0, 0, 0, 0, 0, 64]).unwrap();
        assert_eq!(values, vec![FieldValue::Int(10), FieldValue::Float(2.0)]);
        assert_eq!(pack("<if", &values).unwrap(), vec![10, 0, 0, 0, 0, 0, 0, 64]);
        assert!(unpack("<if", &[10, 0, 0, 0]).is_none());
        assert!(pack("<if", &values[..1]).is_none());
    }

    #[test]
    fn cp1252_replaces_unmappable() {
        assert_eq!(cp1252_encode("a\u{20AC}\u{4E2D}"), vec![b'a', 0x80, b'?']);
        assert_eq!(cp1252_decode(&[0x81, 0x80]), "\u{FFFD}\u{20AC}");
    }
}
