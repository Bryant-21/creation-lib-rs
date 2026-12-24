use crate::function_map::FunctionMap;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptTarget {
    Quest,
    Actor,
    ObjectReference,
    ReferenceAlias,
    MagicEffect,
    Other,
}

impl ScriptTarget {
    pub fn from_papyrus_extends(extends: &str) -> Self {
        match extends.to_ascii_lowercase().as_str() {
            "quest" => Self::Quest,
            "actor" => Self::Actor,
            "objectreference" => Self::ObjectReference,
            "referencealias" => Self::ReferenceAlias,
            "activemagiceffect" => Self::MagicEffect,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SymbolMetadata {
    pub papyrus_name: String,
    pub papyrus_type: String,
    pub property_kind: PropertyKind,
    static_record_kind: Option<String>,
    member_cast: Option<String>,
    members: HashMap<String, String>,
    member_types: HashMap<String, String>,
    members_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyKind {
    MutableState,
    ExternalBinding,
    Intrinsic,
}

impl SymbolMetadata {
    pub fn new(papyrus_name: impl Into<String>, papyrus_type: impl Into<String>) -> Self {
        Self {
            papyrus_name: papyrus_name.into(),
            papyrus_type: papyrus_type.into(),
            property_kind: PropertyKind::ExternalBinding,
            static_record_kind: None,
            member_cast: None,
            members: HashMap::new(),
            member_types: HashMap::new(),
            members_complete: false,
        }
    }

    /// The members are the target script's whole variable list. A name missing from it was dropped after the
    /// calling script compiled, so the GECK reads it as 0 and writes nothing.
    pub fn with_complete_members(mut self) -> Self {
        self.members_complete = true;
        self
    }

    pub fn lacks_member(&self, source_name: &str) -> bool {
        self.members_complete && self.member(source_name).is_none()
    }

    pub fn with_member(mut self, source_name: &str, papyrus_name: &str) -> Self {
        self.members
            .insert(source_name.to_ascii_lowercase(), papyrus_name.to_string());
        self
    }

    pub fn with_typed_member(mut self, source_name: &str, papyrus_name: &str, papyrus_type: &str) -> Self {
        self.member_types.insert(source_name.to_ascii_lowercase(), papyrus_type.to_string());
        self.with_member(source_name, papyrus_name)
    }

    pub fn member_type(&self, source_name: &str) -> Option<&str> {
        self.member_types.get(&source_name.to_ascii_lowercase()).map(String::as_str)
    }

    /// Members live on the script attached to the reference's base, not on a class matching the symbol's type.
    pub fn with_member_cast(mut self, script_class: &str) -> Self {
        self.member_cast = Some(script_class.to_string());
        self
    }

    pub fn member_cast(&self) -> Option<&str> {
        self.member_cast.as_deref()
    }

    pub fn intrinsic(mut self) -> Self {
        self.property_kind = PropertyKind::Intrinsic;
        self
    }

    pub fn with_static_record_kind(mut self, record_kind: &str) -> Self {
        self.static_record_kind = Some(record_kind.to_ascii_lowercase());
        self
    }

    pub fn static_record_kind(&self) -> Option<&str> {
        self.static_record_kind.as_deref()
    }

    pub fn member(&self, source_name: &str) -> Option<&str> {
        self.members
            .get(&source_name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct TargetMetadata {
    pub base_class: ScriptTarget,
    pub game_mode_timer_seconds: f64,
    pub game_mode_timer_id: i64,
    pub game_mode_native_frames: bool,
    /// Papyrus Float expression read for the GameMode timer interval on every restart (a quest's runtime
    /// SetQuestDelay), instead of `game_mode_timer_seconds`.
    pub game_mode_timer_interval: Option<String>,
    /// A statement or event block that cannot be lowered becomes a `B21 unconverted` comment or a
    /// `Module::losses` row instead of failing the script.
    pub lenient_statements: bool,
    /// A quest stage or INFO result script: one function body with no script state or events.
    pub result_script: bool,
    /// GECK OnHit on a weapon script is the wielder hitting something, not the item being hit.
    pub weapon_item: bool,
    pub source_plugin: Option<String>,
    symbols: HashMap<String, SymbolMetadata>,
    /// Source names of forms this script could not bind, with the reason (lenient scripts only).
    unbound_forms: HashMap<String, String>,
    /// xNVSE user-defined function scripts this script calls (`call Udf`): source name -> Papyrus class.
    udf_classes: HashMap<String, String>,
    /// Which `Call` parameters of those UDFs are Int (`short`/`int`/`long`), in order.
    udf_int_params: HashMap<String, Vec<bool>>,
    /// FormLists of script forms (`ListGetFormIndex Scripts (ref.GetScript)`): source name -> the converted classes.
    script_lists: HashMap<String, Vec<String>>,
    /// FO4 re-picks a package only on EvaluatePackage, so a `set` of a variable that package conditions read is
    /// followed by these statements. Keyed `<script class>.<variable>` in lowercase (empty class: this script's own).
    package_watchers: HashMap<String, Vec<String>>,
    /// Lowercase names of this script's `ref` variables that another script sets to a base form
    /// (`Quest.rWeapon = GetRefVariable ...`), so the property is a Form.
    pub form_ref_members: HashSet<String>,
    /// Lowercase names of actors whose `SetPlayerTeammate` stays FO4's own: a quest's escort keeps running its
    /// Escort package instead of following as a hired companion.
    pub quest_teammates: HashSet<String>,
}

pub const UNCOMPILED_FORM: &str = "is in no SCRO entry of the compiled script";
/// The reason for an IDLE the converter skipped (a speaker idle has no FO4 behavior graph).
pub const SKIPPED_IDLE: &str = "has no emitted target record";

impl TargetMetadata {
    pub fn for_extends(extends: &str) -> Self {
        Self {
            base_class: ScriptTarget::from_papyrus_extends(extends),
            game_mode_timer_seconds: 1.0,
            game_mode_timer_id: 0,
            game_mode_native_frames: false,
            game_mode_timer_interval: None,
            lenient_statements: false,
            result_script: false,
            weapon_item: false,
            source_plugin: None,
            symbols: HashMap::new(),
            unbound_forms: HashMap::new(),
            udf_classes: HashMap::new(),
            udf_int_params: HashMap::new(),
            script_lists: HashMap::new(),
            package_watchers: HashMap::new(),
            form_ref_members: HashSet::new(),
            quest_teammates: HashSet::new(),
        }
    }

    /// `class` is the variable's script class, or `""` for this script's own variable.
    pub fn insert_package_watcher(&mut self, class: &str, variable: &str, statement: String) {
        let key = format!("{class}.{variable}").to_ascii_lowercase();
        let statements = self.package_watchers.entry(key).or_default();
        if !statements.contains(&statement) {
            statements.push(statement);
        }
    }

    pub fn package_watchers(&self, class: &str, variable: &str) -> &[String] {
        self.package_watchers.get(&format!("{class}.{variable}").to_ascii_lowercase()).map_or(&[], Vec::as_slice)
    }

    pub fn insert_symbol(&mut self, source_name: &str, metadata: SymbolMetadata) {
        self.symbols
            .insert(source_name.to_ascii_lowercase(), metadata);
    }

    pub fn symbol(&self, source_name: &str) -> Option<&SymbolMetadata> {
        self.symbols.get(&source_name.to_ascii_lowercase())
    }

    pub fn symbols(&self) -> impl Iterator<Item = &SymbolMetadata> {
        self.symbols.values()
    }

    /// The compiled script never referenced `source_name`, so statements naming it are omitted.
    pub fn insert_uncompiled_form(&mut self, source_name: &str) {
        self.insert_unbound_form(source_name, UNCOMPILED_FORM.to_string());
    }

    pub fn insert_unbound_form(&mut self, source_name: &str, reason: String) {
        self.unbound_forms.insert(source_name.to_ascii_lowercase(), reason);
    }

    /// A skipped idle never plays in Fallout 4, so `IsIdlePlayingEx` on it is false.
    pub fn is_skipped_idle(&self, source_name: &str) -> bool {
        self.unbound_form(source_name).is_some_and(|reason| reason == SKIPPED_IDLE)
    }

    pub fn unbound_form(&self, source_name: &str) -> Option<&str> {
        self.unbound_forms.get(&source_name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn insert_udf(&mut self, source_name: &str, papyrus_class: &str) {
        self.udf_classes.insert(source_name.to_ascii_lowercase(), papyrus_class.to_string());
    }

    pub fn udf_class(&self, source_name: &str) -> Option<&str> {
        self.udf_classes.get(&source_name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn insert_udf_int_params(&mut self, source_name: &str, int_params: Vec<bool>) {
        self.udf_int_params.insert(source_name.to_ascii_lowercase(), int_params);
    }

    pub fn udf_int_params(&self, source_name: &str) -> &[bool] {
        self.udf_int_params.get(&source_name.to_ascii_lowercase()).map_or(&[], Vec::as_slice)
    }

    pub fn insert_script_list(&mut self, source_name: &str, papyrus_classes: Vec<String>) {
        self.script_lists.insert(source_name.to_ascii_lowercase(), papyrus_classes);
    }

    pub fn script_list(&self, source_name: &str) -> Option<&[String]> {
        self.script_lists.get(&source_name.to_ascii_lowercase()).map(Vec::as_slice)
    }
}

#[derive(Debug, Clone)]
pub struct FnvScriptContext {
    pub function_map: FunctionMap,
    pub actor_value_map: HashMap<String, String>,
    pub mod_prefix: String,
    pub strict: bool,
    pub script_class_name: String,
    pub papyrus_extends: String,
    pub target: TargetMetadata,
}
