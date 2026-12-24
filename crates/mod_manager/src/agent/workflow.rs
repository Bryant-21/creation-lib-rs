//! `actions` and `workflow`: the controller's named actions, driven one after another over a
//! single controller. Each step is its own transaction; mutating actions need `apply`.

use super::{Agent, finish, render, to_value};
use crate::controller::{CategoryEdit, Controller, Organize, OverwriteChange};
use crate::error::{Error, Result};
use crate::executables::{Executable, definition};
use crate::library::ModChange;
use crate::plugin_state;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    pub action: String,
    pub args: Vec<Value>,
    pub options: Map<String, Value>,
}

const REQUEST_LIMIT: usize = 1024 * 1024;

impl Step {
    /// Parses a request body: a JSON array of `{action, args?, options?}` objects.
    pub fn parse_all(text: &str) -> Result<Vec<Self>> {
        if text.len() > REQUEST_LIMIT {
            return Err(Error::invalid("Manager workflow exceeds 1 MiB."));
        }
        let value = crate::encoding::parse_json(text)?;
        let steps = value
            .as_array()
            .ok_or_else(|| Error::invalid("A workflow must be an array of action objects."))?;
        steps
            .iter()
            .map(|step| {
                serde_json::from_value(step.clone()).map_err(|_| {
                    Error::invalid("Action args must be an array and options must be an object.")
                })
            })
            .collect()
    }
}

/// One entry of the action contract. Explicit exports keep controller internals and credentials
/// out of the command protocol.
#[derive(Debug, Clone, Copy)]
pub struct ActionSpec {
    pub name: &'static str,
    pub mutates: bool,
    /// Space-separated controller fields the result carries.
    pub outputs: &'static str,
    pub signature: &'static str,
}

const fn a(name: &'static str, mutates: bool, outputs: &'static str, signature: &'static str) -> ActionSpec {
    ActionSpec { name, mutates, outputs, signature }
}

pub const ACTIONS: &[ActionSpec] = &[
    a("profiles", false, "profiles deleted_profiles profile_backups", "()"),
    a("mods", false, "rows", "()"),
    a("targets", false, "targets target_id", "()"),
    a("executables", false, "executables", "()"),
    a("downloads", false, "download_jobs download_records", "()"),
    a("history", false, "recovery_history", "()"),
    a("ini", false, "", "(filename)"),
    a("select_profile", false, "profile_id", "(self, profile_id)"),
    a("select_target", false, "target_id", "(self, identifier)"),
    a("create_profile", true, "profiles profile_id", "(self, name, clone=False)"),
    a("rename_profile", true, "profiles", "(self, name)"),
    a("delete_profile", true, "profiles deleted_profiles", "(self, profile_id)"),
    a("restore_profile", true, "profiles profile_id", "(self, profile_id)"),
    a("save_profile_ini", true, "", "(self, name, text, expected)"),
    a("restore_profile_ini", true, "", "(self, name, expected)"),
    a("backup_profile", true, "profile_backups", "(self)"),
    a("review_profile_backup", false, "profile_restore", "(self, identifier)"),
    a("restore_profile_backup", true, "profile_backups", "(self)"),
    a("remove_profile_backup", true, "profile_backups", "(self, identifier)"),
    a("export_recipe", true, "recipe_export", "(self)"),
    a("inspect_recipe", false, "recipe recipe_candidates recipe_suggestions", "(self, path)"),
    a("review_recipe", false, "recipe_plan", "(self, mapping, name)"),
    a("apply_recipe", true, "profiles profile_id", "(self)"),
    a("create_empty_mod", true, "selected_id rows", "(self, name, after='')"),
    a("create_group", true, "selected_id rows", "(self, name, group='')"),
    a("customize", true, "rows", "(self, mod_id, **changes)"),
    a("bulk_organize", true, "rows", "(self, mod_ids, **changes)"),
    a("reorder", true, "rows", "(self, mod_id, priority)"),
    a("set_target_enabled", true, "rows", "(self, mod_ids, enabled)"),
    a("undo_organization", true, "rows", "(self)"),
    a("inspect_mod_name", false, "name_review", "(self, mod_id)"),
    a("rename_mod_name", true, "rows", "(self, name)"),
    a("inspect_mod_field", false, "field_review", "(self, mod_id, field)"),
    a("edit_mod_field", true, "rows", "(self, value)"),
    a("inspect_group_name", false, "group_review", "(self, group)"),
    a("rename_group", true, "rows", "(self, replacement)"),
    a("review_reference_source", false, "relink_review", "(self, mod_id, source)"),
    a("relink_source", true, "rows", "(self, *, accept_identity=False)"),
    a("undo_source_relink", true, "rows", "(self, mod_id)"),
    a("review_source_metadata", false, "source_metadata_review", "(self, mod_id, category_file='')"),
    a("refresh_source_metadata", true, "rows", "(self, selected)"),
    a("undo_source_metadata", true, "rows", "(self, mod_id)"),
    a("review_owned", false, "lifecycle_review", "(self, mod_id)"),
    a("uninstall", true, "rows recovery_history", "(self)"),
    a("review_restore", false, "restore_preview lifecycle_review", "(self, operation_id)"),
    a("restore", true, "selected_id rows recovery_history", "(self)"),
    a("review_prune", false, "prune_review", "(self, operation_id)"),
    a("prune_backup", true, "recovery_history", "(self)"),
    a("review_migration", false, "migration_review", "(self, mod_ids)"),
    a("migrate", true, "rows", "(self)"),
    a("review_reference_removal", false, "reference_review", "(self, mod_ids)"),
    a("remove_references", true, "rows", "(self)"),
    a("preview_export", false, "export_preview", "(self)"),
    a("export", true, "", "(self)"),
    a("inspect_files", false, "file_index", "(self, include_disabled=True)"),
    a("inspect_plugins", false, "plugin_catalog", "(self, *, metadata=False)"),
    a("review_plugins", false, "", "(*, order=None, enabled=None, locked=None)"),
    a("sort_plugins", false, "", "(*, refresh_masterlist=False) — LOOT order as a review_plugins plan"),
    a("apply_plugins", true, "plugin_catalog", "() — consumes the preceding review_plugins plan"),
    a("inspect_archives", false, "archive_index", "(self)"),
    a("inspect_combined_data", false, "combined_index", "(self)"),
    a("inspect_overwrite", false, "overwrite_review overwrite_history", "(self)"),
    a("change_overwrite", true, "overwrite_history rows", "(self, action, name='')"),
    a("review_overwrite_restore", false, "overwrite_restore", "(self, identifier)"),
    a("restore_overwrite", true, "overwrite_history", "(self)"),
    a("review_retained_backup", false, "retained_review", "(self, kind, identifier)"),
    a("remove_retained_backup", true, "", "(self)"),
    a("inspect_categories", false, "categories", "(self)"),
    a("import_nexus_categories", true, "categories", "(self, refresh=True)"),
    a("edit_category", true, "categories", "(self, action, value, replacement='', nexus_id=0)"),
    a("assign_category", true, "rows", "(self, mod_ids, category)"),
    a("inspect_saves", false, "save_index", "(self)"),
    a("inspect_source_saves", false, "save_index", "(self, folder)"),
    a("inspect_global_saves", false, "save_index", "(self)"),
    a("review_save_copy", false, "save_transfer_plan", "(self, path, target_profile='')"),
    a("apply_save_copy", true, "", "(self)"),
    a("inspect_save_backups", false, "save_backups", "(self)"),
    a("review_save_backup", false, "save_transfer_plan", "(self, identifier)"),
    a("inspect_save_header", false, "save_details", "(self, path)"),
    a("inspect_save_plugins", false, "save_inspections", "(self, path)"),
    a("preview_save_screenshot", false, "save_images", "(self, path)"),
    a("compare_save_profile", false, "save_comparisons", "(self, path)"),
    a("compare_save_to", false, "save_comparisons", "(self, path, target)"),
    a("review_target", false, "target_review", "(self, name, game_root, identifier='')"),
    a("apply_target", true, "targets target_id", "(self, *, automatic=True, archive='', nxm='')"),
    a("prepare_target_f4se", true, "targets", "(self, *, archive='', nxm='')"),
    a("review_target_root_setup", false, "root_setup_review", "(self, *, restore=False)"),
    a("apply_target_root_setup", true, "targets", "(self, *, accept_root_writes=False)"),
    a("save_executable", true, "executables", "(**Executable fields)"),
    a("remove_executable", true, "executables", "(self, executable_id)"),
    a("inspect_nexus_mod", false, "nexus_states", "(self, mod_id)"),
    a("nexus_account_action", true, "nexus_states", "(self, mod_id, action)"),
    a("review_download", false, "download_review", "(self, path, *, imported=False)"),
    a("download", true, "download_jobs download_records", "(nxm_url)"),
    a("resume_download", true, "download_jobs download_records", "(self, identifier)"),
    a("remove_download_job", true, "download_jobs", "(self, identifier)"),
    a("updates", false, "updates nexus_states", "(*, check=False, files=False)"),
];

fn spec(name: &str) -> Result<&'static ActionSpec> {
    ACTIONS.iter().find(|s| s.name == name).ok_or_else(|| {
        Error::invalid(format!(
            "Unknown manager action: {name}. Use manager actions to list the contract."
        ))
    })
}

/// The arguments of one step: positional first, else the option of the same name.
struct Call<'a> {
    name: &'a str,
    args: &'a [Value],
    options: &'a Map<String, Value>,
    used: RefCell<BTreeSet<&'static str>>,
    positional: Cell<usize>,
}

impl<'a> Call<'a> {
    fn new(step: &'a Step) -> Self {
        Self {
            name: &step.action,
            args: &step.args,
            options: &step.options,
            used: RefCell::default(),
            positional: Cell::new(0),
        }
    }

    fn raw(&self, index: Option<usize>, key: &'static str) -> Option<&'a Value> {
        self.used.borrow_mut().insert(key);
        if let Some(index) = index {
            self.positional.set(self.positional.get().max(index + 1));
            if let Some(value) = self.args.get(index) {
                return Some(value);
            }
        }
        self.options.get(key)
    }

    fn wrong(&self, key: &str, wanted: &str) -> Error {
        Error::invalid(format!("Action {} needs {key} as {wanted}.", self.name))
    }

    fn text_or(&self, index: Option<usize>, key: &'static str, default: Option<&str>) -> Result<String> {
        match (self.raw(index, key), default) {
            (Some(Value::String(text)), _) => Ok(text.clone()),
            (None, Some(default)) => Ok(default.to_owned()),
            _ => Err(self.wrong(key, "a string")),
        }
    }

    fn text(&self, index: usize, key: &'static str) -> Result<String> {
        self.text_or(Some(index), key, None)
    }

    fn flag(&self, index: Option<usize>, key: &'static str, default: bool) -> Result<bool> {
        match self.raw(index, key) {
            Some(Value::Bool(flag)) => Ok(*flag),
            None => Ok(default),
            _ => Err(self.wrong(key, "a boolean")),
        }
    }

    fn int(&self, index: Option<usize>, key: &'static str, default: Option<i64>) -> Result<i64> {
        match (self.raw(index, key), default) {
            (Some(value), _) if value.as_i64().is_some() => Ok(value.as_i64().unwrap_or(0)),
            (None, Some(default)) => Ok(default),
            _ => Err(self.wrong(key, "an integer")),
        }
    }

    fn list(&self, index: usize, key: &'static str) -> Result<Vec<String>> {
        self.strings(self.raw(Some(index), key), key)
    }

    fn strings(&self, value: Option<&Value>, key: &str) -> Result<Vec<String>> {
        value
            .and_then(Value::as_array)
            .and_then(|items| items.iter().map(|v| v.as_str().map(str::to_owned)).collect())
            .ok_or_else(|| self.wrong(key, "a list of strings"))
    }

    /// An option that was not given is `None`; one that was must be a string.
    fn opt_text(&self, key: &'static str) -> Result<Option<String>> {
        match self.raw(None, key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            _ => Err(self.wrong(key, "a string")),
        }
    }

    fn opt_flag(&self, key: &'static str) -> Result<Option<bool>> {
        match self.raw(None, key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            _ => Err(self.wrong(key, "a boolean")),
        }
    }

    fn opt_int(&self, key: &'static str) -> Result<Option<i64>> {
        match self.raw(None, key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value.as_i64().map(Some).ok_or_else(|| self.wrong(key, "an integer")),
        }
    }

    /// Rejects arguments no parameter read.
    fn done(&self) -> Result<()> {
        let used = self.used.borrow();
        if self.args.len() > self.positional.get() {
            return Err(Error::invalid(format!("Action {} got too many arguments.", self.name)));
        }
        if let Some(key) = self.options.keys().find(|key| !used.contains(key.as_str())) {
            return Err(Error::invalid(format!("Action {} got an unexpected option {key}.", self.name)));
        }
        Ok(())
    }
}

fn pairs(call: &Call<'_>, value: &Value, key: &str) -> Result<BTreeMap<String, String>> {
    value
        .as_object()
        .and_then(|map| map.iter().map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect())
        .ok_or_else(|| call.wrong(key, "an object of strings"))
}

fn connect(c: &mut Controller) -> Result<()> {
    if c.state.nexus.nexus_client.is_none() {
        c.connect_nexus("", false)?;
        finish(c)?;
    }
    Ok(())
}

/// The controller field `name` as JSON (identity-keyed maps key on the identity's JSON text).
fn output(c: &Controller, name: &str) -> Result<Value> {
    let s = &c.state;
    let r = &s.reviews;
    let keyed = |map: Vec<(String, Value)>| Value::Object(map.into_iter().collect());
    match name {
        "profiles" => to_value(&s.profiles),
        "deleted_profiles" => to_value(&s.deleted_profiles),
        "profile_backups" => to_value(&s.profile_backups),
        "rows" => to_value(&s.rows),
        "targets" => to_value(&s.targets),
        "target_id" => Ok(json!(s.target_id)),
        "executables" => to_value(&s.executables),
        "download_jobs" => to_value(&s.nexus.download_jobs),
        "download_records" => to_value(&s.nexus.download_records),
        "recovery_history" => to_value(&s.recovery_history),
        "profile_id" => Ok(json!(s.profile_id)),
        "selected_id" => Ok(json!(s.selected_id)),
        "profile_restore" => to_value(&r.profile_restore),
        "recipe_export" => Ok(json!(r.recipe_export)),
        "recipe" => to_value(&r.recipe),
        "recipe_candidates" => to_value(&r.recipe_candidates),
        "recipe_suggestions" => to_value(&r.recipe_suggestions),
        "recipe_plan" => to_value(&r.recipe_plan),
        "name_review" => Ok(json!(r.name_review.as_ref().map(render::name_review))),
        "field_review" => Ok(json!(r.field_review.as_ref().map(render::field_review))),
        "group_review" => Ok(json!(r.group_review.as_ref().map(render::group_review))),
        "relink_review" => to_value(&r.relink_review),
        "source_metadata_review" => to_value(&r.source_metadata_review),
        "lifecycle_review" => to_value(&r.lifecycle_review),
        "restore_preview" => to_value(&r.restore_preview),
        "prune_review" => to_value(&r.prune_review),
        "migration_review" => to_value(&r.migration_review),
        "reference_review" => to_value(&r.reference_review),
        "export_preview" => to_value(&r.export_preview),
        "file_index" => optional(s.indexes.file_index.as_deref(), render::file_index),
        "plugin_catalog" => to_value(&s.indexes.plugin_catalog),
        "archive_index" => optional(s.indexes.archive_index.as_deref(), render::archive_index),
        "combined_index" => optional(s.indexes.combined_index.as_deref(), render::combined_index),
        "overwrite_review" => to_value(&r.overwrite_review),
        "overwrite_history" => to_value(&s.overwrite_history),
        "overwrite_restore" => to_value(&r.overwrite_restore),
        "retained_review" => to_value(&r.retained_review),
        "categories" => to_value(&s.categories),
        "save_index" => to_value(&s.indexes.save_index),
        "save_transfer_plan" => to_value(&r.save_transfer_plan),
        "save_backups" => to_value(&s.saves.save_backups),
        "save_details" => render::recent(&s.saves.save_details),
        "save_inspections" => render::recent(&s.saves.save_inspections),
        "save_images" => Ok(render::images(&s.saves.save_images)),
        "save_comparisons" => render::recent(&s.saves.save_comparisons),
        "target_review" => to_value(&r.target_review),
        "root_setup_review" => to_value(&r.root_setup_review),
        "nexus_states" => Ok(keyed(
            c.updates
                .states
                .iter()
                .map(|(id, state)| (json!(id).to_string(), render::nexus_state(state)))
                .collect(),
        )),
        "download_review" => to_value(&r.download_review),
        "updates" => Ok(keyed(
            c.updates.updates.iter().map(|(id, version)| (json!(id).to_string(), json!(version))).collect(),
        )),
        _ => Err(Error::invalid(format!("Unsupported manager response field: {name}"))),
    }
}

fn optional<T>(value: Option<&T>, render: impl Fn(&T) -> Result<Value>) -> Result<Value> {
    value.map_or(Ok(Value::Null), render)
}

fn executable(call: &Call<'_>) -> Result<Executable> {
    let mut fields = call.options.clone();
    for key in ["id", "title", "binary", "arguments", "working_directory", "mode", "instance_id", "hidden", "steam_app_id"] {
        call.used.borrow_mut().insert(key);
    }
    if fields.contains_key("hidden") && !fields["hidden"].is_boolean() {
        return Err(call.wrong("hidden", "a boolean"));
    }
    fields.retain(|_, value| !value.is_null());
    definition(Executable::from_value(&Value::Object(fields))?)
}

fn locked_pairs(call: &Call<'_>, value: Option<&Value>) -> Result<Option<Vec<(String, usize)>>> {
    let Some(value) = value.filter(|v| !v.is_null()) else { return Ok(None) };
    let bad = || call.wrong("locked", "a list of [name, index] pairs");
    value
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|pair| {
            let pair = pair.as_array().filter(|p| p.len() == 2).ok_or_else(bad)?;
            Ok((pair[0].as_str().ok_or_else(bad)?.to_owned(), pair[1].as_u64().ok_or_else(bad)? as usize))
        })
        .collect::<Result<_>>()
        .map(Some)
}

impl Agent {
    pub fn actions(&self) -> Value {
        let actions: Vec<Value> = ACTIONS
            .iter()
            .map(|s| {
                json!({
                    "action": s.name,
                    "requires_apply": s.mutates,
                    "signature": s.signature,
                    "outputs": s.outputs.split_whitespace().collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({"version": 1, "actions": actions, "atomic": false})
    }

    /// Runs `steps` in order against one controller. Nothing runs unless every step is a known
    /// action and every mutating one is allowed by `apply`.
    pub fn workflow(&self, root: &Path, profile_name: &str, target: &str, steps: &[Step], apply: bool) -> Result<Value> {
        if steps.is_empty() || steps.len() > 64 {
            return Err(Error::invalid("Use 1 to 64 workflow steps."));
        }
        for step in steps {
            if spec(&step.action)?.mutates && !apply {
                return Err(Error::invalid("This workflow changes library state. Pass --apply to execute it."));
            }
        }
        self.with_manager(root, profile_name, |c| {
            if !target.is_empty() {
                c.select_target(target)?;
            }
            let mut plan = None;
            let mut results = Vec::new();
            for (index, step) in steps.iter().enumerate() {
                match self.execute(c, step, &mut plan) {
                    Ok(result) => results.push(result),
                    Err(error) => {
                        return Err(Error::invalid(format!(
                            "Workflow step {} ({}) failed: {}. {} earlier steps completed; each mutation is its own transaction.",
                            index + 1,
                            step.action,
                            error,
                            results.len()
                        )));
                    }
                }
            }
            Ok(json!({"profile_id": c.state.profile_id, "target_id": c.state.target_id, "results": results}))
        })
    }

    fn execute(&self, c: &mut Controller, step: &Step, plan: &mut Option<plugin_state::Review>) -> Result<Value> {
        let spec = spec(&step.action)?;
        let call = Call::new(step);
        let mut extra = json!({});
        match spec.name {
            "profiles" | "mods" | "targets" | "executables" | "downloads" | "history" => call.done()?,
            "ini" => {
                let name = call.text(0, "filename")?;
                call.done()?;
                let scope = c.scope().ok_or_else(|| Error::invalid("Open a library first."))?;
                let profile = c
                    .state
                    .profiles
                    .iter()
                    .find(|p| p.id == c.state.profile_id)
                    .ok_or_else(|| Error::invalid("Choose a local profile first."))?;
                extra = json!(crate::profile_state::effective_ini(
                    &scope.root(),
                    &profile.id,
                    &scope.target_id(),
                    &name,
                    &profile.files
                )?);
            }
            "review_plugins" => {
                let order = call.opt_list("order")?;
                let enabled = call.opt_list("enabled")?;
                let locked = locked_pairs(&call, call.raw(None, "locked"))?;
                call.done()?;
                c.inspect_plugins(true)?;
                finish(c)?;
                let catalog = c
                    .state
                    .indexes
                    .plugin_catalog
                    .clone()
                    .ok_or_else(|| Error::invalid("Inspect plugins first."))?;
                let catalog = std::sync::Arc::new(catalog);
                let review = plugin_state::review(&catalog, order.as_deref(), enabled.as_deref(), locked.as_deref())?;
                let active: Vec<String> = review.enabled.iter().cloned().collect();
                let indices = plugin_state::indices(&catalog, &review.order, &active)?;
                extra = json!({
                    "plan": {"catalog": to_value(&*review.catalog)?, "order": review.order,
                             "enabled": active, "locked": review.locked},
                    "indices": indices,
                });
                *plan = Some(review);
            }
            "sort_plugins" => {
                let refresh = call.flag(None, "refresh_masterlist", false)?;
                call.done()?;
                c.inspect_plugins(true)?;
                finish(c)?;
                let catalog = std::sync::Arc::new(
                    c.state.indexes.plugin_catalog.clone().ok_or_else(|| Error::invalid("Inspect plugins first."))?,
                );
                let draft = crate::loot::Draft {
                    order: catalog.plugins.iter().map(|p| p.name.clone()).collect(),
                    active: catalog.plugins.iter().filter(|p| p.enabled).map(|p| crate::text::fold(&p.name)).collect(),
                    locked: catalog.locked.clone(),
                    catalog: catalog.clone(),
                };
                let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
                let sink = slot.clone();
                c.sort_plugins_loot(draft, refresh, move |_, sorted| {
                    *sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sorted);
                    Ok(())
                })?;
                finish(c)?;
                let sorted = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .ok_or_else(|| Error::invalid("The LOOT sort did not finish."))?;
                extra = json!({"sort": to_value(&sorted)?});
                match plugin_state::review(&catalog, Some(&sorted.order), None, None) {
                    Ok(review) => *plan = Some(review),
                    Err(e) => extra["review_error"] = json!(e.to_string()),
                }
            }
            "apply_plugins" => {
                call.done()?;
                let review = plan
                    .take()
                    .ok_or_else(|| Error::invalid("Use review_plugins before apply_plugins in the same workflow."))?;
                c.apply_plugins(review)?;
                finish(c)?;
            }
            "save_executable" => {
                let item = executable(&call)?;
                call.done()?;
                c.save_executable(item)?;
                finish(c)?;
            }
            "download" => {
                let url = call.text(0, "nxm_url")?;
                call.done()?;
                connect(c)?;
                let link = c.accept_nxm(&url, None)?;
                let identity = (link.game.clone(), link.mod_id, link.file_id);
                c.download_nxm(&identity)?;
                finish(c)?;
            }
            "resume_download" => {
                let id = call.text(0, "identifier")?;
                call.done()?;
                let library = c.library.clone().ok_or_else(|| Error::invalid("Open a library first."))?;
                let job = crate::downloads::DownloadQueue::new(&library).get(&id)?;
                if !Controller::download_local_recovery(&job) {
                    connect(c)?;
                }
                c.resume_download(&id)?;
                finish(c)?;
            }
            "updates" => {
                let check = call.flag(None, "check", false)?;
                let files = call.flag(None, "files", false)?;
                call.done()?;
                connect(c)?;
                c.state.nexus.auto_file_checks = files;
                c.prepare_updates(files)?;
                if check && c.now() >= c.updates.next_update {
                    if files {
                        c.check_nexus_batch(false)?;
                    } else {
                        c.check_updates(false)?;
                    }
                    finish(c)?;
                }
                extra = json!({
                    "schedule": c.updates.record(),
                    "next_check_seconds": (c.updates.next_update - c.now()).max(0.0),
                });
            }
            name => {
                if matches!(name, "inspect_nexus_mod" | "nexus_account_action")
                    || name == "import_nexus_categories" && call.flag(Some(0), "refresh", true)?
                {
                    connect(c)?;
                }
                dispatch(c, name, &call)?;
                call.done()?;
                finish(c)?;
            }
        }
        let mut result = json!({"action": spec.name, "status": c.state.status, "result": extra});
        for field in spec.outputs.split_whitespace() {
            result[field] = output(c, field)?;
        }
        Ok(result)
    }
}

impl Call<'_> {
    fn opt_list(&self, key: &'static str) -> Result<Option<Vec<String>>> {
        match self.raw(None, key) {
            None | Some(Value::Null) => Ok(None),
            value => self.strings(value, key).map(Some),
        }
    }
}

fn dispatch(c: &mut Controller, name: &str, call: &Call<'_>) -> Result<()> {
    match name {
        "select_profile" => c.select_profile(&call.text(0, "profile_id")?),
        "select_target" => c.select_target(&call.text(0, "identifier")?),
        "create_profile" => c.create_profile(&call.text(0, "name")?, call.flag(Some(1), "clone", false)?),
        "rename_profile" => c.rename_profile(&call.text(0, "name")?),
        "delete_profile" => c.delete_profile(&call.text(0, "profile_id")?),
        "restore_profile" => c.restore_profile(&call.text(0, "profile_id")?),
        "save_profile_ini" => {
            let expected = call.raw(Some(2), "expected").cloned().unwrap_or(Value::Null);
            c.save_profile_ini(&call.text(0, "name")?, &call.text(1, "text")?, expected)
        }
        "restore_profile_ini" => {
            let expected = call.raw(Some(1), "expected").cloned().unwrap_or(Value::Null);
            c.restore_profile_ini(&call.text(0, "name")?, expected)
        }
        "backup_profile" => c.backup_profile(),
        "review_profile_backup" => c.review_profile_backup(&call.text(0, "identifier")?),
        "restore_profile_backup" => c.restore_profile_backup(),
        "remove_profile_backup" => c.remove_profile_backup(&call.text(0, "identifier")?),
        "export_recipe" => c.export_recipe(),
        "inspect_recipe" => c.inspect_recipe(PathBuf::from(call.text(0, "path")?)),
        "review_recipe" => {
            let mapping = call.raw(Some(0), "mapping").ok_or_else(|| call.wrong("mapping", "an object"))?;
            c.review_recipe(pairs(call, mapping, "mapping")?, &call.text(1, "name")?)
        }
        "apply_recipe" => c.apply_recipe(),
        "create_empty_mod" => c.create_empty_mod(&call.text(0, "name")?, &call.text_or(Some(1), "after", Some(""))?),
        "create_group" => c.create_group(&call.text(0, "name")?, &call.text_or(Some(1), "group", Some(""))?),
        "customize" => {
            let change = ModChange {
                enabled: call.opt_flag("enabled")?,
                group: call.opt_text("group")?,
                tags: call.opt_text("tags")?,
                notes: call.opt_text("notes")?,
            };
            c.customize(&call.text(0, "mod_id")?, change)
        }
        "bulk_organize" => {
            let change = Organize {
                enabled: call.opt_flag("enabled")?,
                group: call.opt_text("group")?,
                priority: call.opt_int("priority")?,
            };
            c.bulk_organize(call.list(0, "mod_ids")?, change)
        }
        "reorder" => c.reorder(&call.text(0, "mod_id")?, call.int(Some(1), "priority", None)?),
        "set_target_enabled" => c.set_target_enabled(call.list(0, "mod_ids")?, call.flag(Some(1), "enabled", true)?),
        "undo_organization" => c.undo_organization(),
        "inspect_mod_name" => c.inspect_mod_name(&call.text(0, "mod_id")?),
        "rename_mod_name" => c.rename_mod_name(&call.text(0, "name")?),
        "inspect_mod_field" => c.inspect_mod_field(&call.text(0, "mod_id")?, &call.text(1, "field")?),
        "edit_mod_field" => c.edit_mod_field(&call.text(0, "value")?),
        "inspect_group_name" => c.inspect_group_name(&call.text(0, "group")?),
        "rename_group" => c.rename_group(&call.text(0, "replacement")?),
        "review_reference_source" => c.review_reference_source(&call.text(0, "mod_id")?, &call.text(1, "source")?),
        "relink_source" => c.relink_source(call.flag(None, "accept_identity", false)?),
        "undo_source_relink" => c.undo_source_relink(&call.text(0, "mod_id")?),
        "review_source_metadata" => {
            c.review_source_metadata(&call.text(0, "mod_id")?, &call.text_or(Some(1), "category_file", Some(""))?)
        }
        "refresh_source_metadata" => c.refresh_source_metadata(call.list(0, "selected")?),
        "undo_source_metadata" => c.undo_source_metadata(&call.text(0, "mod_id")?),
        "review_owned" => c.review_owned(&call.text(0, "mod_id")?),
        "uninstall" => c.uninstall(),
        "review_restore" => c.review_restore(&call.text(0, "operation_id")?),
        "restore" => c.restore(),
        "review_prune" => c.review_prune(&call.text(0, "operation_id")?),
        "prune_backup" => c.prune_backup(),
        "review_migration" => c.review_migration(call.list(0, "mod_ids")?),
        "migrate" => c.migrate(),
        "review_reference_removal" => c.review_reference_removal(call.list(0, "mod_ids")?),
        "remove_references" => c.remove_references(),
        "preview_export" => c.preview_export(),
        "export" => c.export(),
        "inspect_files" => c.inspect_files(call.flag(Some(0), "include_disabled", true)?),
        "inspect_plugins" => c.inspect_plugins(call.flag(None, "metadata", false)?),
        "inspect_archives" => c.inspect_archives(),
        "inspect_combined_data" => c.inspect_combined_data(),
        "inspect_overwrite" => c.inspect_overwrite(),
        "change_overwrite" => {
            let change = match call.text(0, "action")?.as_str() {
                "clear" => OverwriteChange::Clear,
                "copy" => OverwriteChange::Copy(call.text_or(Some(1), "name", Some(""))?),
                _ => return Err(Error::invalid("Overwrite action must be clear or copy.")),
            };
            c.change_overwrite(change)
        }
        "review_overwrite_restore" => c.review_overwrite_restore(&call.text(0, "identifier")?),
        "restore_overwrite" => c.restore_overwrite(),
        "review_retained_backup" => c.review_retained_backup(&call.text(0, "kind")?, &call.text(1, "identifier")?),
        "remove_retained_backup" => c.remove_retained_backup(),
        "inspect_categories" => c.inspect_categories(),
        "import_nexus_categories" => c.import_nexus_categories(call.flag(Some(0), "refresh", true)?),
        "edit_category" => {
            let (action, value) = (call.text(0, "action")?, call.text(1, "value")?);
            let edit = match action.as_str() {
                "save" => CategoryEdit::Save { name: value, nexus_id: call.int(Some(3), "nexus_id", Some(0))? },
                "rename" => CategoryEdit::Rename { name: value, replacement: call.text_or(Some(2), "replacement", Some(""))? },
                "remove" => CategoryEdit::Remove { name: value },
                _ => return Err(Error::invalid("Category action must be save, rename or remove.")),
            };
            for key in ["replacement", "nexus_id"] {
                call.raw(None, key);
            }
            call.positional.set(call.positional.get().max(if action == "save" { 4 } else { 3 }));
            c.edit_category(edit)
        }
        "assign_category" => {
            let category = call.raw(Some(1), "category").cloned().unwrap_or(Value::Null);
            c.assign_category(call.list(0, "mod_ids")?, category)
        }
        "inspect_saves" => c.inspect_saves(),
        "inspect_source_saves" => c.inspect_source_saves(call.text(0, "folder")?),
        "inspect_global_saves" => c.inspect_global_saves(),
        "review_save_copy" => c.review_save_copy(&call.text(0, "path")?, &call.text_or(Some(1), "target_profile", Some(""))?),
        "apply_save_copy" => c.apply_save_copy(),
        "inspect_save_backups" => c.inspect_save_backups(),
        "review_save_backup" => c.review_save_backup(&call.text(0, "identifier")?),
        "inspect_save_header" => c.inspect_save_header(&call.text(0, "path")?),
        "inspect_save_plugins" => c.inspect_save_plugins(&call.text(0, "path")?),
        "preview_save_screenshot" => c.preview_save_screenshot(&call.text(0, "path")?),
        "compare_save_profile" => c.compare_save_profile(&call.text(0, "path")?),
        "compare_save_to" => c.compare_save_to(&call.text(0, "path")?, &call.text(1, "target")?),
        "review_target" => c.review_target(
            &call.text(0, "name")?,
            &call.text(1, "game_root")?,
            &call.text_or(Some(2), "identifier", Some(""))?,
        ),
        "apply_target" => c.apply_target(
            call.flag(None, "automatic", true)?,
            &call.text_or(None, "archive", Some(""))?,
            &call.text_or(None, "nxm", Some(""))?,
        ),
        "prepare_target_f4se" => c.prepare_target_f4se(
            &call.text_or(None, "archive", Some(""))?,
            &call.text_or(None, "nxm", Some(""))?,
        ),
        "review_target_root_setup" => c.review_target_root_setup(call.flag(None, "restore", false)?),
        "apply_target_root_setup" => c.apply_target_root_setup(call.flag(None, "accept_root_writes", false)?),
        "remove_executable" => c.remove_executable(&call.text(0, "executable_id")?),
        "inspect_nexus_mod" => c.inspect_nexus_mod(&call.text(0, "mod_id")?),
        "nexus_account_action" => c.nexus_account_action(&call.text(0, "mod_id")?, &call.text(1, "action")?),
        "review_download" => c.review_download(PathBuf::from(call.text(0, "path")?), call.flag(None, "imported", false)?),
        "remove_download_job" => c.remove_download_job(&call.text(0, "identifier")?),
        other => Err(Error::invalid(format!("Unknown manager action: {other}."))),
    }
}
