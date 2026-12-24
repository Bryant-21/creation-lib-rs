//! `Plugin`: RAII wrapper over a `plugin_runtime` handle.
//!
//! Behaviours kept on purpose: header setters for `masters` / `master_sizes` / `size` raise
//! `KeyError("unsupported header field: ...")`, and `encode_form_ref(.., add_missing)` extends a copy of the
//! master list, not the plugin.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::{EspError, EspResult};
use crate::plugin_runtime as rt;
use crate::plugin_runtime::authoring::authoring_serialize::language_display_name;
use crate::plugin_runtime::strings::language_code;
use crate::plugin_runtime::{
    plugin_handle_collect_assets_native, plugin_handle_collect_worldspace_terrain_ids_json,
    plugin_handle_walk_dependencies_native,
};
use crate::record_view::{FormRef, encode_form_ref, normalize_form_id};

const TES4_LOCALIZED_FLAG: u32 = 0x80;
const STRING_TABLE_SUFFIXES: [&str; 3] = ["strings", "ilstrings", "dlstrings"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSummary {
    pub form_id: u32,
    pub signature: String,
    pub editor_id: Option<String>,
}

fn summary((form_id, signature, editor_id): (u32, String, Option<String>)) -> RecordSummary {
    RecordSummary {
        form_id,
        signature,
        editor_id,
    }
}

/// `(form_key, editor_id, signature, local object id, form id)`.
pub type RecordIndexRow = (String, String, String, u32, u32);

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub form_id: u32,
    pub signature: String,
    pub editor_id: Option<String>,
    pub full_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchOptions {
    pub mode: String,
    pub match_full: bool,
    pub read_full: bool,
    pub signatures: Vec<String>,
    pub case_sensitive: bool,
    pub limit: Option<usize>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            mode: "glob".into(),
            match_full: false,
            read_full: false,
            signatures: Vec::new(),
            case_sensitive: false,
            limit: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeaderView {
    pub masters: Vec<String>,
    pub master_sizes: Vec<u64>,
    pub version: f64,
    pub next_object_id: u32,
    pub author: String,
    pub description: String,
    pub flags: u32,
    pub is_localized: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalizedStrings {
    pub default_language: String,
    /// The default language's table.
    pub strings: BTreeMap<u32, String>,
    pub by_language: BTreeMap<String, BTreeMap<u32, String>>,
    pub table_types: BTreeMap<u32, String>,
}

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    pub game: Option<String>,
    pub strings_dir: Option<PathBuf>,
    pub strings_dirs: Vec<PathBuf>,
    pub language: Option<String>,
    pub lazy_index: bool,
    /// Defer decompressing record bodies until first access.
    pub lazy_compressed: bool,
}

/// A record handed to [`Plugin::add_record`]; `form_version` / `version2` of `None` keep the writer's default.
#[derive(Debug, Clone, Default)]
pub struct NewRecord {
    pub signature: String,
    pub form_id: u32,
    pub flags: u32,
    pub version_control: u32,
    pub form_version: Option<u16>,
    pub version2: Option<u16>,
    /// `(signature, data, semantic_type)`
    pub subrecords: Vec<(String, Vec<u8>, Option<String>)>,
}

pub struct Plugin {
    handle: u64,
    closed: bool,
    name: String,
    file_path: Option<PathBuf>,
    game: Option<String>,
}

fn is_string_table(name_lower: &str) -> bool {
    Path::new(name_lower)
        .extension()
        .is_some_and(|ext| STRING_TABLE_SUFFIXES.iter().any(|s| ext == *s))
}

fn strings_dir_has_plugin(dir: &Path, plugin_stem: &str) -> bool {
    let prefix = format!("{}_", plugin_stem.to_lowercase());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        source_vfs::is_file(&entry.path()) && name.starts_with(&prefix) && is_string_table(&name)
    })
}

fn resolve_strings_dir(path: &Path, options: &LoadOptions) -> Option<PathBuf> {
    if options.strings_dir.is_some() {
        return options.strings_dir.clone();
    }
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let sibling = path.parent().map(|dir| dir.join("Strings"));
    if let Some(sibling) = sibling.filter(|dir| strings_dir_has_plugin(dir, &stem)) {
        return Some(sibling);
    }
    let found = options
        .strings_dirs
        .iter()
        .find(|dir| strings_dir_has_plugin(dir, &stem));
    found.or(options.strings_dirs.first()).cloned()
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Moves `temp` over `target`, renaming `<temp stem>_*.{strings,ilstrings,dlstrings}` beside `target` to `<target stem>_*`.
pub fn replace_plugin_with_localized_sidecars(temp: &Path, target: &Path) -> EspResult<()> {
    let io = |err: std::io::Error| EspError::io(err.to_string());
    let strings_dir = target
        .parent()
        .map(|dir| dir.join("Strings"))
        .unwrap_or_else(|| PathBuf::from("Strings"));
    if source_vfs::is_dir(&strings_dir) {
        let temp_prefix = format!(
            "{}_",
            temp.file_stem().unwrap_or_default().to_string_lossy()
        );
        let target_stem = target
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut sidecars: Vec<_> = std::fs::read_dir(&strings_dir)
            .map_err(io)?
            .flatten()
            .collect();
        sidecars.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());
        for entry in sidecars {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_lowercase();
            if source_vfs::is_file(&entry.path())
                && is_string_table(&lower)
                && lower.starts_with(&temp_prefix.to_lowercase())
            {
                // the prefix is a case-insensitive match of the same length, so the byte slice is on a char boundary
                let final_name = format!("{target_stem}_{}", &name[temp_prefix.len()..]);
                std::fs::rename(entry.path(), strings_dir.join(final_name)).map_err(io)?;
            }
        }
    }
    std::fs::rename(temp, target).map_err(io)
}

impl Plugin {
    fn from_handle(handle: u64) -> EspResult<Plugin> {
        let (name, file_path, game, _language) = rt::plugin_handle_identity_native(handle)?;
        Ok(Plugin {
            handle,
            closed: false,
            name: if name.is_empty() {
                "Plugin.esp".into()
            } else {
                name
            },
            file_path: (!file_path.is_empty()).then(|| PathBuf::from(file_path)),
            game,
        })
    }

    pub fn load(path: &Path, options: &LoadOptions) -> EspResult<Plugin> {
        let strings_dir = resolve_strings_dir(path, options).map(|dir| path_str(&dir));
        let path_text = path_str(path);
        let (game, strings_dir, language) = (
            options.game.as_deref(),
            strings_dir.as_deref(),
            options.language.as_deref(),
        );
        let handle = if options.lazy_index {
            rt::plugin_handle_load_index_native(&path_text, game, strings_dir, language)?
        } else {
            rt::plugin_handle_load_native(&path_text, game, strings_dir, language, !options.lazy_compressed)?
        };
        Self::from_handle(handle)
    }

    pub fn from_bytes(data: &[u8], plugin_name: &str, game: Option<&str>) -> EspResult<Plugin> {
        let handle =
            rt::plugin_handle_from_bytes_native(data, plugin_name, game, true, None, None, None)?;
        let mut plugin = Self::from_handle(handle)?;
        plugin.name = plugin_name.to_owned();
        if let Some(game) = game {
            plugin.game = Some(game.to_owned());
        }
        Ok(plugin)
    }

    pub fn new(plugin_name: &str, game: &str) -> EspResult<Plugin> {
        let plugin = Self::from_handle(rt::plugin_handle_new_no_py(plugin_name, Some(game)))?;
        let legacy_version = match game {
            "oblivion" => Some(0.8),
            "fo3" | "fnv" => Some(0.94),
            _ => None,
        };
        if let Some(version) = legacy_version {
            plugin.set_header_field("version", &json!(version))?;
        }
        Ok(plugin)
    }

    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// Plugin file name; follows `file_path` once the plugin has one.
    pub fn name(&self) -> &str {
        self.file_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or(&self.name)
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    pub fn game(&self) -> Option<&str> {
        self.game.as_deref()
    }

    pub fn save(&mut self, path: Option<&Path>) -> EspResult<PathBuf> {
        let target = path
            .map(Path::to_path_buf)
            .or_else(|| self.file_path.clone())
            .ok_or_else(|| EspError::value("No output path specified"))?;
        rt::plugin_handle_save_native(self.handle, &path_str(&target))?;
        self.name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.file_path = Some(target.clone());
        Ok(target)
    }

    pub fn to_bytes(&self) -> EspResult<Vec<u8>> {
        rt::plugin_handle_to_bytes_native(self.handle)
    }

    /// `true` only for the call that actually released the handle.
    pub fn close(&mut self) -> bool {
        if self.closed {
            return false;
        }
        self.closed = true;
        rt::plugin_handle_close_native(self.handle)
    }

    pub fn header(&self) -> EspResult<HeaderView> {
        let (_, _, _, _, header, _, _) = rt::plugin_handle_get_meta_native(self.handle, false)?;
        let (version, _, next_object_id, author, description, masters, master_sizes, _, flags, ..) =
            header;
        Ok(HeaderView {
            masters,
            master_sizes,
            version: f64::from(version),
            next_object_id,
            author,
            description,
            flags,
            is_localized: flags & TES4_LOCALIZED_FLAG != 0,
        })
    }

    /// Settable fields: author, description, flags, next_object_id, version, is_localized.
    pub fn set_header_field(&self, field: &str, value: &Value) -> EspResult<()> {
        rt::plugin_handle_set_header_field_native(self.handle, field, value)
    }

    /// Always `KeyError`: the field name `size` has never been accepted by the runtime.
    pub fn set_header_size(&self, size: u32) -> EspResult<()> {
        self.set_header_field("size", &json!(size))
    }

    pub fn header_size(&self) -> EspResult<usize> {
        Ok(rt::plugin_handle_get_meta_native(self.handle, false)?.3)
    }

    pub fn masters(&self) -> EspResult<Vec<String>> {
        Ok(self.header()?.masters)
    }

    pub fn is_localized(&self) -> EspResult<bool> {
        Ok(self.header()?.is_localized)
    }

    pub fn record_count(&self) -> EspResult<usize> {
        Ok(rt::plugin_handle_get_meta_native(self.handle, true)?.5)
    }

    pub fn add_master(&self, name: &str, size: u64) -> EspResult<()> {
        rt::plugin_handle_add_master_native(self.handle, name, Some(size))
    }

    pub fn set_masters(&self, masters: &[(String, u64)]) -> EspResult<()> {
        rt::plugin_handle_set_masters_native(self.handle, masters.to_vec())
    }

    pub fn ensure_source_chain(
        &self,
        source: &Plugin,
        include_source_plugin: bool,
    ) -> EspResult<()> {
        let include = include_source_plugin.then(|| source.name().to_owned());
        rt::plugin_handle_ensure_source_masters_native(self.handle, source.masters()?, include)
    }

    pub fn allocate_form_id(&self) -> EspResult<u32> {
        rt::plugin_handle_allocate_form_id_native(self.handle)
    }

    pub fn normalize_form_id(&self, raw: u32) -> EspResult<FormRef> {
        Ok(normalize_form_id(raw, self.name(), &self.masters()?))
    }

    pub fn encode_form_ref(&self, form_ref: &FormRef, add_missing: bool) -> EspResult<u32> {
        let mut masters = self.masters()?;
        encode_form_ref(form_ref, self.name(), &mut masters, add_missing)
    }

    pub fn record_summary(&self, form_id: u32) -> EspResult<Option<RecordSummary>> {
        Ok(rt::plugin_handle_record_summary_native(self.handle, form_id)?.map(summary))
    }

    pub fn records(&self) -> EspResult<Vec<RecordSummary>> {
        let mut records = Vec::new();
        for form_id in rt::plugin_handle_record_form_ids_native(self.handle, None)? {
            records.extend(self.record_summary(form_id)?);
        }
        Ok(records)
    }

    pub fn record_index_rows(
        &self,
        signatures: Option<&[&str]>,
        form_keys: Option<&[&str]>,
    ) -> EspResult<Vec<RecordIndexRow>> {
        let owned =
            |values: Option<&[&str]>| values.map(|v| v.iter().map(|s| s.to_string()).collect());
        rt::plugin_handle_record_index_rows_native(self.handle, owned(signatures), owned(form_keys))
    }

    pub fn group_signatures(&self) -> EspResult<Vec<(String, usize)>> {
        rt::plugin_handle_group_signatures_native(self.handle)
    }

    pub fn search_records(
        &self,
        pattern: &str,
        options: &SearchOptions,
    ) -> EspResult<Vec<SearchHit>> {
        let signatures = (!options.signatures.is_empty()).then(|| options.signatures.clone());
        let rows = rt::plugin_handle_search_records_native(
            self.handle,
            pattern.to_owned(),
            &options.mode,
            options.match_full,
            options.read_full,
            signatures,
            options.case_sensitive,
            options.limit,
        )?;
        Ok(rows
            .into_iter()
            .map(|(form_id, signature, editor_id, full_name)| SearchHit {
                form_id,
                signature,
                editor_id,
                full_name,
            })
            .collect())
    }

    pub fn eid_index(&self) -> EspResult<HashMap<String, Vec<String>>> {
        rt::plugin_handle_record_eid_index_native(self.handle)
    }

    pub fn index_stats(&self) -> EspResult<HashMap<String, usize>> {
        rt::plugin_handle_index_stats_native(self.handle)
    }

    pub fn assets_by_kind(&self, kind: &str) -> EspResult<Vec<(String, String)>> {
        rt::plugin_handle_assets_by_kind_native(self.handle, kind)
    }

    /// Assets as dicts (`owner_claims` decoded, empty claims replaced by the asset's own claim).
    pub fn collect_assets(
        &self,
        master_plugins: &[&Plugin],
        asset_kinds: Option<Vec<String>>,
        signatures: Option<Vec<String>>,
        form_keys: Option<Vec<String>>,
    ) -> EspResult<Vec<Value>> {
        let masters = master_plugins.iter().map(|plugin| plugin.handle).collect();
        let payload = plugin_handle_collect_assets_native(
            vec![self.handle],
            masters,
            asset_kinds,
            signatures,
            form_keys,
        )?;
        Ok(payload.into_iter().map(asset_to_json).collect())
    }

    pub fn walk_dependencies(
        &self,
        master_plugins: &[&Plugin],
        root_form_keys: &[&str],
        policy_json: &str,
        strict: bool,
    ) -> EspResult<Value> {
        let masters = master_plugins.iter().map(|plugin| plugin.handle).collect();
        let roots = root_form_keys.iter().map(|key| key.to_string()).collect();
        let (records, assets, errors, unresolved, timing) = plugin_handle_walk_dependencies_native(
            vec![self.handle],
            masters,
            roots,
            policy_json,
            strict,
        )?;
        Ok(json!({
            "reached_records": records.into_iter().map(|r| json!({
                "form_key": r.0, "signature": r.1, "defined_in": r.2, "master_plugin": r.3, "is_override": r.4,
                "eid": r.5, "walk_depth": r.6, "walker_pass": r.7, "added_by_form_key": r.8,
            })).collect::<Vec<_>>(),
            "assets": assets.into_iter().map(|a| json!({
                "asset_kind": a.0, "source_path": a.1, "source_form_key": a.2, "source_record_signature": a.3,
                "source_subrecord_sig": a.4, "walk_depth": a.5, "walker_pass": a.6,
            })).collect::<Vec<_>>(),
            "errors": errors,
            "unresolved_form_keys": unresolved,
            "timing": timing.into_iter().map(|(k, v)| (k, json!(v))).collect::<serde_json::Map<_, _>>(),
        }))
    }

    pub fn collect_worldspace_terrain_ids(
        &self,
        worldspace_editor_id: &str,
        min_x: i32,
        min_y: i32,
        max_x: i32,
        max_y: i32,
    ) -> EspResult<Value> {
        let text = plugin_handle_collect_worldspace_terrain_ids_json(
            self.handle,
            worldspace_editor_id,
            min_x,
            min_y,
            max_x,
            max_y,
        )
        .map_err(EspError::runtime)?;
        serde_json::from_str(&text).map_err(|err| EspError::value(err.to_string()))
    }

    pub fn referenced_form_ids(&self, form_id: u32) -> EspResult<Vec<u32>> {
        rt::plugin_handle_get_referenced_form_ids_native(self.handle, form_id)
    }

    pub fn referencing_form_ids(&self, form_id: u32) -> EspResult<Vec<u32>> {
        rt::plugin_handle_get_referencing_form_ids_native(self.handle, form_id)
    }

    pub fn form_id_chain(&self, form_id: u32) -> EspResult<Vec<u32>> {
        rt::plugin_handle_get_form_id_chain_native(self.handle, form_id)
    }

    pub fn addon_nodes_by_index_id(&self, index_id: u32) -> EspResult<Vec<RecordSummary>> {
        Ok(
            rt::plugin_handle_addon_node_summaries_by_index_id_native(self.handle, index_id)?
                .into_iter()
                .map(summary)
                .collect(),
        )
    }

    pub fn referenced_form_keys(&self, form_key: &str) -> EspResult<Vec<String>> {
        rt::plugin_handle_get_referenced_form_keys_native(self.handle, form_key)
    }

    pub fn referenced_form_keys_by_subrecord(
        &self,
        form_key: &str,
        subrecord_sig: &str,
    ) -> EspResult<Vec<String>> {
        rt::plugin_handle_get_referenced_form_keys_by_subrecord_native(
            self.handle,
            form_key,
            subrecord_sig,
        )
    }

    /// DIAL topics owned (QNAM) by the given raw quest form ids; needs a `lazy_index` load.
    pub fn lazy_quest_topics(&self, quest_form_ids: &std::collections::HashSet<u32>) -> EspResult<Vec<rt::QuestTopic>> {
        rt::plugin_handle_lazy_quest_topics_native(self.handle, quest_form_ids)
    }

    pub fn referencing_form_keys(&self, form_key: &str) -> EspResult<Vec<String>> {
        rt::plugin_handle_get_referencing_form_keys_native(self.handle, form_key)
    }

    pub fn add_record(&self, record: NewRecord) -> EspResult<u32> {
        rt::plugin_handle_add_record_raw_native(
            self.handle,
            record.signature,
            record.form_id,
            record.flags,
            record.version_control,
            record.form_version,
            record.version2,
            record.subrecords,
        )
    }

    pub fn remove_record(&self, form_id: u32) -> EspResult<bool> {
        rt::plugin_handle_remove_record_native(self.handle, form_id)
    }

    /// Turns the `rekey` overrides into this plugin's own records (raw FormID → raw FormID, references included; a
    /// re-keyed record's EDID becomes `editor_ids[new FormID]`) and drops the `drop` records with their CELL/WRLD/DIAL
    /// child groups. Needs a fully loaded plugin.
    pub fn rekey_and_drop(
        &self,
        rekey: &HashMap<u32, u32>,
        drop: &std::collections::HashSet<u32>,
        editor_ids: &HashMap<u32, String>,
    ) -> EspResult<rt::RekeyReport> {
        rt::plugin_handle_rekey_and_drop_native(self.handle, rekey, drop, editor_ids)
    }

    /// Raw FormIDs of master `master_index` that the plugin's records reference (VMAD, struct and condition
    /// members included). Needs a fully loaded plugin.
    pub fn referenced_master_form_ids(&self, master_index: u32) -> EspResult<std::collections::HashSet<u32>> {
        rt::plugin_handle_referenced_master_form_ids_native(self.handle, master_index)
    }

    /// A bare 24-bit object id is resolved to the stored form id first.
    pub fn remove_record_by_form_id(&self, form_id: u32) -> EspResult<bool> {
        let mut form_id = form_id;
        if form_id <= 0x00FF_FFFF
            && let Some(found) = self.record_summary(form_id)?
        {
            form_id = found.form_id;
        }
        self.remove_record(form_id)
    }

    pub fn upsert_authoring_record(&self, record: &Value) -> EspResult<String> {
        rt::plugin_handle_replace_authoring_record_native(self.handle, record.to_string())
    }

    pub fn read_authoring_record(
        &self,
        form_id: u32,
        keep_present_fields: bool,
    ) -> EspResult<Option<Value>> {
        rt::plugin_handle_read_authoring_record_native(self.handle, form_id, keep_present_fields)?
            .map(|text| serde_json::from_str(&text).map_err(|err| EspError::value(err.to_string())))
            .transpose()
    }

    fn copy_from(
        &self,
        source: &Plugin,
        form_id: u32,
        as_new: bool,
    ) -> EspResult<Option<RecordSummary>> {
        if source.closed {
            return Err(EspError::value(
                "source_plugin must be native-backed for handle copy",
            ));
        }
        let mut required = source.masters()?;
        required.push(source.name().to_owned());
        for name in required {
            if name.to_lowercase() != self.name().to_lowercase() {
                self.add_master(&name, 0)?;
            }
        }
        match rt::plugin_handle_copy_record_native(source.handle, form_id, self.handle, as_new)? {
            Some(copied) => self.record_summary(copied),
            None => Ok(None),
        }
    }

    /// Copies `form_id` from `source` under a freshly allocated local id.
    pub fn copy_record(&self, source: &Plugin, form_id: u32) -> EspResult<Option<RecordSummary>> {
        self.copy_from(source, form_id, true)
    }

    /// Copies `form_ids` of `source` (which may be a `lazy_index` load) as overrides in one batch; `source`'s
    /// masters must already be this plugin's. Returns the FormIDs inserted, in input order.
    pub fn copy_overrides(&self, source: &Plugin, form_ids: &[u32]) -> EspResult<Vec<u32>> {
        rt::plugin_handle_copy_overrides_native(source.handle, form_ids, self.handle)
    }

    /// Copies `form_id` from `source` keeping its identity (an override).
    pub fn copy_override(&self, source: &Plugin, form_id: u32) -> EspResult<Option<RecordSummary>> {
        self.copy_from(source, form_id, false)
    }

    pub fn localized_strings(&self) -> EspResult<LocalizedStrings> {
        let (default_language, _, by_language_rows, table_type_rows) =
            rt::plugin_handle_get_strings_native(self.handle, None)?;
        let default_language = language_code(Some(&default_language));
        let mut by_language: BTreeMap<String, BTreeMap<u32, String>> = BTreeMap::new();
        for (language, id, text) in by_language_rows {
            by_language.entry(language).or_default().insert(id, text);
        }
        Ok(LocalizedStrings {
            strings: by_language
                .get(&default_language)
                .cloned()
                .unwrap_or_default(),
            default_language,
            by_language,
            table_types: table_type_rows.into_iter().collect(),
        })
    }

    pub fn set_localized_strings(
        &self,
        values: HashMap<u32, String>,
        language: Option<&str>,
        table_types: Option<HashMap<u32, String>>,
    ) -> EspResult<()> {
        let language = language_code(Some(language.unwrap_or("en")));
        rt::plugin_handle_set_localized_strings_native(
            self.handle,
            values,
            Some(&language),
            table_types,
        )
    }

    pub fn set_localized_strings_by_language(
        &self,
        values_by_language: HashMap<String, HashMap<u32, String>>,
        preferred_language: Option<&str>,
        table_types: Option<HashMap<u32, String>>,
    ) -> EspResult<()> {
        let tables = values_by_language
            .into_iter()
            .map(|(language, values)| (language_code(Some(&language)), values))
            .collect();
        rt::plugin_handle_set_localized_strings_by_language_native(
            self.handle,
            tables,
            preferred_language,
            table_types,
        )
    }

    pub fn resolve_string(
        &self,
        string_id: u32,
        language: Option<&str>,
    ) -> EspResult<Option<String>> {
        rt::plugin_handle_resolve_string_native(self.handle, string_id, language)
    }

    /// Language display name (`"English"`) to text.
    pub fn resolve_string_values(&self, string_id: u32) -> EspResult<BTreeMap<String, String>> {
        Ok(
            rt::plugin_handle_resolve_string_values_native(self.handle, string_id)?
                .into_iter()
                .map(|(language, text)| (language_display_name(&language).to_owned(), text))
                .collect(),
        )
    }

    pub fn set_localized_field_values(
        &self,
        string_id: u32,
        values_by_language: HashMap<String, String>,
        preferred_language: Option<&str>,
        table_type: Option<&str>,
    ) -> EspResult<()> {
        rt::plugin_handle_set_localized_field_values_native(
            self.handle,
            string_id,
            values_by_language,
            preferred_language,
            table_type.filter(|t| !t.is_empty()),
        )
    }

    pub fn allocate_localized_string_id(&self, preferred_start: u32) -> EspResult<u32> {
        rt::plugin_handle_allocate_localized_string_id_native(self.handle, preferred_start)
    }

    /// Writes the string tables beside `plugin_path` (default: this plugin's own path); empty when not localized.
    pub fn save_localized_strings(&self, plugin_path: Option<&Path>) -> EspResult<Vec<PathBuf>> {
        if !self.is_localized()? {
            return Ok(Vec::new());
        }
        let written = rt::plugin_handle_save_localized_strings_native(
            self.handle,
            plugin_path.map(path_str).as_deref(),
        )?;
        Ok(written.into_iter().map(PathBuf::from).collect())
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        self.close();
    }
}

type IdleNode = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<(String, String)>,
);
type OwnerClaim = (
    String,
    String,
    String,
    Vec<IdleNode>,
    Vec<(String, String, String, String)>,
);
type CollectedAsset = (
    String,
    String,
    String,
    String,
    String,
    Option<(f32, f32, f32)>,
    Vec<OwnerClaim>,
);

fn idle_topology_to_json(nodes: Vec<IdleNode>) -> Vec<Value> {
    nodes
        .into_iter()
        .map(|node| {
            json!({
                "form_key": node.0, "model_path": node.1, "parent_form_key": node.2, "previous_form_key": node.3,
                "conditions": node.4.into_iter().map(|(signature, raw_hex)| json!({"signature": signature, "raw_hex": raw_hex})).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn asset_to_json(item: CollectedAsset) -> Value {
    let (asset_type, source_path, source_form_key, record_sig, subrecord_sig, wire_point, claims) =
        item;
    let owner_claims: Vec<Value> = if claims.is_empty() {
        vec![json!({
            "source_form_key": source_form_key, "source_record_signature": record_sig,
            "source_subrecord_sig": subrecord_sig, "idle_topology": [],
        })]
    } else {
        claims
            .into_iter()
            .map(|(form_key, signature, subrecord, idle, armor)| {
                let mut claim = json!({
                    "source_form_key": form_key, "source_record_signature": signature,
                    "source_subrecord_sig": subrecord, "idle_topology": idle_topology_to_json(idle),
                });
                if !armor.is_empty() {
                    claim["armor_family"] = armor
                        .into_iter()
                        .map(|m| json!({"armor_form_key": m.0, "owner_form_key": m.1, "source_subrecord_sig": m.2, "source_path": m.3}))
                        .collect();
                }
                claim
            })
            .collect()
    };
    json!({
        "asset_type": asset_type, "source_path": source_path, "source_form_key": source_form_key,
        "source_record_signature": record_sig, "source_subrecord_sig": subrecord_sig,
        "workshop_wire_point": wire_point.map(|(x, y, z)| [f64::from(x), f64::from(y), f64::from(z)]),
        "owner_claims": owner_claims,
    })
}
