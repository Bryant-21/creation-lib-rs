//! `install`: reviews a package (optionally applying it) through the same prepare, review and
//! install jobs the UI runs. The review token pins everything the review depended on.

use super::{Agent, finish, to_value};
use crate::controller::Controller;
use crate::encoding;
use crate::error::{Error, Result};
use crate::fomod::Choices;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

const CHOICES_LIMIT: usize = 256 * 1024;

/// Installer adjustments: destination remaps (`null` excludes one), extra sources and repairs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Adjustments {
    pub mapping: BTreeMap<String, Option<String>>,
    pub additions: BTreeMap<String, String>,
    pub repairs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstallOptions {
    /// Manual payload root inside the package.
    pub root: String,
    pub name: String,
    pub apply: bool,
    /// Owned mod id to reinstall (or merge into).
    pub replace: String,
    /// `replace` or `merge`.
    pub mode: String,
    pub target: String,
    pub manual: bool,
    /// Referenced mod id to update additively.
    pub overlay: String,
    /// FOMOD compatibility: `mo2` or `schema`.
    pub policy: String,
    pub disabled: bool,
    pub adjustments: Adjustments,
    pub choices: Choices,
    /// The review token a previous run returned; a changed plan is refused.
    pub expect: String,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            root: String::new(),
            name: String::new(),
            apply: false,
            replace: String::new(),
            mode: "replace".into(),
            target: String::new(),
            manual: false,
            overlay: String::new(),
            policy: "mo2".into(),
            disabled: false,
            adjustments: Adjustments::default(),
            choices: Choices::new(),
            expect: String::new(),
        }
    }
}

impl Agent {
    pub fn install(&self, root: &Path, profile_name: &str, package: &Path, options: &InstallOptions) -> Result<Value> {
        if !["replace", "merge"].contains(&options.mode.as_str()) {
            return Err(Error::invalid("Install mode must be replace or merge."));
        }
        if to_value(&options.choices)?.to_string().len() > CHOICES_LIMIT {
            return Err(Error::invalid("Installer choices must be a JSON object within 256 KiB."));
        }
        self.with_manager(root, profile_name, |c| self.install_with(c, package, options))
    }

    fn install_with(&self, c: &mut Controller, package: &Path, options: &InstallOptions) -> Result<Value> {
        if !options.target.is_empty() {
            c.select_target(&options.target)?;
        }
        c.prepare_install(package, &options.replace, options.manual, None, &options.overlay)?;
        finish(c)?;
        if options.policy != "mo2" {
            c.change_fomod_policy(&options.policy)?;
            finish(c)?;
        }
        let install = &mut c.state.install;
        install.install_mapping = options.adjustments.mapping.clone();
        install.install_additions = options.adjustments.additions.clone();
        install.install_repairs = options.adjustments.repairs.clone();
        install.enable_on_install = !options.disabled;
        install.choices = options.choices.clone();
        install.install_mode = options.mode.clone();
        let package_text = package.to_string_lossy().into_owned();
        let name = if !options.name.is_empty() {
            options.name.clone()
        } else if let Some(&row) = c.state.rows_by_id.get(&options.replace) {
            c.state.rows[row].name.clone()
        } else {
            package.file_stem().unwrap_or_default().to_string_lossy().into_owned()
        };
        let prepared = c
            .state
            .install
            .prepared
            .clone()
            .ok_or_else(|| Error::invalid("Prepare a package first."))?;
        let (mut steps, mut errors) = (Value::Array(vec![]), Vec::new());
        if let Some(fomod) = &prepared.fomod {
            let evaluation = fomod.evaluate(&options.choices, &prepared.environment, &self.op())?;
            errors = evaluation.errors;
            steps = to_value(&evaluation.steps)?;
        }
        let mut plan = json!({});
        if errors.is_empty() {
            match c.review_install(&options.root).and_then(|()| finish(c)) {
                Ok(()) => plan = to_value(&c.state.install.install_plan)?,
                Err(error) if !options.apply => {
                    errors.push(error.to_string());
                    c.state.error.clear();
                }
                Err(error) => return Err(error),
            }
        }
        let prepared = c.state.install.prepared.as_ref().unwrap_or(&prepared);
        let environment = &prepared.environment;
        let token = encoding::digest(
            &json!([
                to_value(&crate::package::signature(package)?)?,
                to_value(&prepared.package.signatures())?,
                to_value(&prepared.replacement_review)?,
                plan,
                to_value(&options.choices)?,
                package_text,
                options.replace,
                options.mode,
                options.root,
                options.target,
                options.policy,
                to_value(&options.adjustments)?,
                options.disabled,
                prepared.overlay_review.as_ref().map(|review| json!([
                    review.library_id, review.profile_id, review.target_id, review.base_id,
                    review.name, review.source, review.token,
                ])),
                json!([
                    environment.game_version,
                    environment.fomm_version,
                    environment.complete,
                    environment.extender_versions,
                    environment.files.iter().collect::<Vec<_>>(),
                ]),
            ]),
            true,
            true,
        );
        if !options.expect.is_empty() && token != options.expect {
            return Err(Error::invalid("Installer plan changed since the supplied review token."));
        }
        let mut result = json!({
            "package": package_text,
            "fomod": prepared.fomod.is_some(),
            "steps": steps,
            "errors": errors,
            "plan": plan,
            "review_token": token,
            "applied": false,
        });
        if options.apply {
            if !errors.is_empty() {
                return Err(Error::invalid(errors.join("\n")));
            }
            c.install(&name, &options.root)?;
            finish(c)?;
            result["applied"] = json!(true);
            result["mod_id"] = json!(c.state.selected_id);
        }
        Ok(result)
    }
}
