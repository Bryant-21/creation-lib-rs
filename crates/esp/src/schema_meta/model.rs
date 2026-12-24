//! Owned schema metadata mirroring the Python `creation_lib.esp.schema.base` dataclasses.
//! `notes` and `target_map` are Python-only and intentionally absent.

use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FieldParseKind {
    Raw,
    #[default]
    Parsed,
    ParsedWithRawFallback,
    CustomCodec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConditionSpec {
    pub field: String,
    #[serde(default = "eq")]
    pub operator: String,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub values: Vec<Value>,
}

fn eq() -> String {
    "eq".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArraySpec {
    pub layout: String,
    #[serde(default)]
    pub element_kind: Option<String>,
    #[serde(default)]
    pub element_codec: Option<String>,
    #[serde(default)]
    pub count_field: Option<String>,
    #[serde(default)]
    pub count_codec: Option<String>,
    #[serde(default)]
    pub count_transform: Option<String>,
    #[serde(default)]
    pub count_record_field: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnionVariantSpec {
    #[serde(alias = "id")]
    pub name: String,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    #[serde(default)]
    pub conditions: Vec<ConditionSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldSpec {
    #[serde(alias = "id")]
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub enum_ref: Option<String>,
    #[serde(default)]
    pub formlink_target: Option<String>,
    #[serde(default)]
    pub formlink_targets: Vec<String>,
    #[serde(default)]
    pub null_allowed: bool,
    #[serde(default)]
    pub presence_conditions: Vec<ConditionSpec>,
    #[serde(default, rename(deserialize = "fields"))]
    pub nested_fields: Vec<FieldSpec>,
    #[serde(default)]
    pub union_selector: Option<String>,
    #[serde(default)]
    pub union_variants: Vec<UnionVariantSpec>,
    #[serde(default)]
    pub array: Option<ArraySpec>,
    /// The embedded JSON stores the Python `authoring_label` under `display_label`.
    #[serde(default, rename(deserialize = "display_label"))]
    pub authoring_label: Option<String>,
    #[serde(default)]
    pub default_value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubrecordSpec {
    #[serde(alias = "id")]
    pub sig: String,
    #[serde(default)]
    pub kind: FieldParseKind,
    #[serde(default)]
    pub display_label: Option<String>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub fields: Option<Vec<FieldSpec>>,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub localized: bool,
    #[serde(default)]
    pub enum_ref: Option<String>,
    #[serde(default)]
    pub formlink_target: Option<String>,
    #[serde(default)]
    pub formlink_targets: Vec<String>,
    #[serde(default)]
    pub null_allowed: bool,
    #[serde(default, rename = "enum")]
    pub enum_rows: Option<Vec<(i64, String)>>,
    #[serde(default)]
    pub flags: Option<Vec<(i64, String)>>,
    #[serde(default)]
    pub struct_layout: Option<Vec<Value>>,
    #[serde(default)]
    pub presence_conditions: Vec<ConditionSpec>,
    #[serde(default)]
    pub union_selector: Option<String>,
    #[serde(default)]
    pub union_variants: Vec<UnionVariantSpec>,
    #[serde(default)]
    pub array: Option<ArraySpec>,
    #[serde(default)]
    pub row_label: Option<String>,
    #[serde(default)]
    pub authoring_layout: Option<String>,
    #[serde(default)]
    pub authoring_key: Option<String>,
    #[serde(default)]
    pub scope_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordFlagBit {
    pub bit: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RecordFlagsSpec {
    #[serde(default)]
    pub valid_mask: u64,
    #[serde(default)]
    pub permissive: bool,
    #[serde(default)]
    pub bits: Vec<RecordFlagBit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordSpec {
    #[serde(alias = "id")]
    pub sig: String,
    #[serde(default)]
    pub subrecords: Vec<SubrecordSpec>,
    #[serde(default)]
    pub display_label: Option<String>,
    #[serde(default)]
    pub order_hint: Vec<String>,
    #[serde(default)]
    pub header_flags: u32,
    #[serde(default)]
    pub record_flags: Option<RecordFlagsSpec>,
}

/// `values`/`labels` rows are `(value, text)` pairs, as in Python.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnumDef {
    pub id: String,
    pub name: String,
    pub values: Vec<(Number, String)>,
    pub labels: Vec<(Number, String)>,
    pub aliases: Vec<(String, String)>,
    pub scope: String,
    pub storage_kind: String,
    pub byte_width: u32,
    pub default_value: Option<Number>,
}

impl EnumDef {
    pub fn token_for_value(&self, value: i64) -> Option<&str> {
        self.values.iter().find(|(v, _)| *v == Number::from(value)).map(|(_, t)| t.as_str())
    }

    pub fn label_for_value(&self, value: i64) -> Option<&str> {
        self.labels
            .iter()
            .find(|(v, _)| *v == Number::from(value))
            .map(|(_, t)| t.as_str())
            .or_else(|| self.token_for_value(value))
    }

    pub fn resolve_token<'a>(&'a self, token: &'a str) -> &'a str {
        let normalized = token.trim();
        self.aliases
            .iter()
            .find(|(legacy, _)| legacy == normalized)
            .map_or(normalized, |(_, canonical)| canonical.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GameSchema {
    pub game: String,
    pub records: Vec<RecordSpec>,
    pub header_version: f64,
    pub localized_support: bool,
    pub enums: BTreeMap<String, EnumDef>,
    pub(crate) record_index: HashMap<String, usize>,
}

impl GameSchema {
    pub fn record(&self, sig: &str) -> Option<&RecordSpec> {
        self.record_index.get(sig).map(|&i| &self.records[i])
    }
}
