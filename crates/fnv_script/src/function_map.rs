use crate::error::FnvScriptError;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct FunctionMap {
    entries: Arc<HashMap<String, FunctionEntry>>,
    overrides: HashMap<String, FunctionEntry>,
    /// Script-extender commands (lowercase name -> plugin) that lower to a per-statement stub when unmapped.
    extender_stubs: Arc<HashMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionEntry {
    pub name: String,
    pub shape: EntryShape,
    pub arg_kinds: Vec<String>,
    pub return_kind: String,
    /// Values for omitted trailing optional arguments (TES4 `Lock`, `SetEssential`), aligned to the last parameters.
    pub defaults: Vec<f64>,
    /// `rewrite: comment_out`: a statement call becomes a comment whatever its arguments. In an expression it is
    /// still a [`EntryShape::Drop`] error.
    pub comment_out: bool,
    /// xNVSE string commands that edit a string_var in place: the result is assigned back to this argument.
    pub assign_back: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EntryShape {
    Papyrus {
        template: String,
    },
    Expansion {
        template: String,
    },
    Drop {
        reason: String,
        strict_failure: bool,
    },
}

#[derive(Debug, Deserialize)]
struct RawEntry {
    papyrus: Option<String>,
    expansion: Option<String>,
    rewrite: Option<String>,
    reason: Option<String>,
    strict_failure: Option<bool>,
    #[serde(default)]
    arg_kinds: Vec<String>,
    return_kind: Option<String>,
    #[serde(default)]
    defaults: Vec<f64>,
    assign_back: Option<usize>,
}

impl FunctionMap {
    pub fn from_yaml(s: &str) -> Result<Self, FnvScriptError> {
        if s.trim().is_empty() {
            return Ok(Self {
                entries: Arc::default(),
                overrides: HashMap::new(),
                extender_stubs: Arc::default(),
            });
        }

        let raw: HashMap<String, RawEntry> =
            serde_saphyr::from_str(s).map_err(|err| FnvScriptError::Parse {
                line: 0,
                col: 0,
                msg: format!("function_map: {err}"),
            })?;

        let mut entries = HashMap::new();
        for (name, entry) in raw {
            let arg_kinds = entry
                .arg_kinds
                .into_iter()
                .map(|kind| normalize_arg_kind(&name, &kind))
                .collect::<Result<Vec<_>, _>>()?;
            let comment_out = entry.rewrite.as_deref() == Some("comment_out");
            let shape = if let Some(template) = entry.papyrus {
                validate_template_arguments(&name, &template, &arg_kinds)?;
                EntryShape::Papyrus { template }
            } else if let Some(template) = entry.expansion {
                validate_template_arguments(&name, &template, &arg_kinds)?;
                EntryShape::Expansion { template }
            } else if matches!(entry.rewrite.as_deref(), Some("drop_with_warning" | "comment_out")) {
                EntryShape::Drop {
                    reason: entry.reason.unwrap_or_else(|| "no FO4 equivalent".into()),
                    strict_failure: entry.strict_failure.unwrap_or(true),
                }
            } else {
                return Err(FnvScriptError::Parse {
                    line: 0,
                    col: 0,
                    msg: format!("function_map: '{name}' missing papyrus/expansion/rewrite"),
                });
            };

            entries.insert(
                normalize_name(&name),
                FunctionEntry {
                    name,
                    shape,
                    arg_kinds,
                    return_kind: entry.return_kind.unwrap_or_else(|| "void".into()),
                    defaults: entry.defaults,
                    comment_out,
                    assign_back: entry.assign_back,
                },
            );
        }

        Ok(Self { entries: Arc::new(entries), overrides: HashMap::new(), extender_stubs: Arc::default() })
    }

    /// Adds the extender command list (`plugin<TAB>command` lines, `#` comments). An unmapped call to one of
    /// these becomes a per-statement stub instead of failing the script.
    pub fn with_extender_stubs(mut self, list: &str) -> Self {
        let stubs = Arc::make_mut(&mut self.extender_stubs);
        for line in list.lines().filter(|line| !line.trim().is_empty() && !line.starts_with('#')) {
            if let Some((plugin, name)) = line.split_once('\t') {
                stubs.entry(normalize_name(name.trim())).or_insert_with(|| plugin.trim().to_string());
            }
        }
        self
    }

    pub fn with_entries(mut self, other: Self) -> Self {
        self.overrides.extend(Arc::unwrap_or_clone(other.entries));
        self.overrides.extend(other.overrides);
        self
    }

    pub fn extender_stub(&self, name: &str) -> Option<&str> {
        self.extender_stubs.get(&normalize_name(name)).map(String::as_str)
    }

    pub fn get(&self, name: &str) -> Option<&FunctionEntry> {
        let key = normalize_name(name);
        self.overrides.get(&key).or_else(|| self.entries.get(&key))
    }

    /// A `Name/arity` entry (for GECK optional arguments) wins over the plain `Name` one.
    pub fn get_for_arity(&self, name: &str, arity: usize) -> Option<&FunctionEntry> {
        self.get(&format!("{name}/{arity}")).or_else(|| self.get(name))
    }

    pub fn len(&self) -> usize {
        self.entries.len() + self.overrides.keys().filter(|name| !self.entries.contains_key(*name)).count()
    }
}

fn normalize_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn normalize_arg_kind(function_name: &str, kind: &str) -> Result<String, FnvScriptError> {
    let normalized = kind.trim().to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "actor"
            | "actor_value"
            | "anim_group"
            | "array"
            | "axis"
            | "bool"
            | "crit_stage"
            | "faction"
            | "format"
            | "float"
            | "formkey"
            | "ignored"
            | "int"
            | "message"
            | "misc_stat"
            | "name"
            | "object"
            | "object_reference"
            | "package"
            | "perk"
            | "quest"
            | "reputation"
            | "sex"
            | "string"
            | "topic"
            | "var"
            | "video"
    ) {
        Ok(normalized)
    } else {
        Err(FnvScriptError::Parse {
            line: 0,
            col: 0,
            msg: format!("function_map: '{function_name}' has unsupported arg kind '{kind}'"),
        })
    }
}

fn validate_template_arguments(
    function_name: &str,
    template: &str,
    arg_kinds: &[String],
) -> Result<(), FnvScriptError> {
    let arg_count = arg_kinds.len();
    // An `ignored` GECK argument has no FO4 counterpart; the template never reads it.
    let mut referenced = arg_kinds.iter().map(|kind| kind == "ignored").collect::<Vec<_>>();
    let mut remainder = template;
    while let Some(start) = remainder.find("{arg") {
        remainder = &remainder[start + 4..];
        let Some(end) = remainder.find('}') else {
            return Err(template_error(
                function_name,
                "contains an unterminated argument placeholder",
            ));
        };
        let index_text = &remainder[..end];
        let index = index_text.parse::<usize>().map_err(|_| {
            template_error(
                function_name,
                &format!("contains malformed argument placeholder '{{arg{index_text}}}'"),
            )
        })?;
        let Some(slot) = referenced.get_mut(index) else {
            return Err(template_error(
                function_name,
                &format!(
                    "references argument {index}, but arg_kinds declares {arg_count} argument(s)"
                ),
            ));
        };
        *slot = true;
        remainder = &remainder[end + 1..];
    }

    if let Some(index) = referenced.iter().position(|seen| !seen) {
        return Err(template_error(
            function_name,
            &format!("declares argument {index}, but the template does not consume it"),
        ));
    }
    Ok(())
}

fn template_error(function_name: &str, detail: &str) -> FnvScriptError {
    FnvScriptError::Parse {
        line: 0,
        col: 0,
        msg: format!("function_map: '{function_name}' {detail}"),
    }
}
