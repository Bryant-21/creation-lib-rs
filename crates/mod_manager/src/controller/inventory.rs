use super::Controller;
use super::scoped::grouped;
use crate::conflicts::{self, IndexOptions};
use crate::error::{Error, Result};
use crate::plugin_inventory::{self, Scope};
use crate::plugin_state::{self, Catalog, Plugin};
use crate::text::fold;
use crate::{archive_index, combined_data, reference_removal};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const OPEN: &str = "Open a library first.";
const NO_PROFILE: &str = "Select a local game profile first.";

impl Controller {
    pub fn preview_export(&mut self) -> Result<()> {
        let library = self.require_library(OPEN)?;
        self.state.reviews.export_preview = None;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Indexing enabled mods and file conflicts",
            false,
            move |op| library.export_plan(&profile, op),
            |c, plan| {
                c.state.indexes.conflict_pairs = plan
                    .conflicts
                    .iter()
                    .map(|(path, names)| (path.clone(), names.clone()))
                    .collect();
                let status = format!(
                    "Ready to stage {} file{}; {} file conflict{} resolved by priority.",
                    grouped(plan.files.len()),
                    if plan.files.len() == 1 { "" } else { "s" },
                    grouped(plan.conflicts.len()),
                    if plan.conflicts.len() == 1 { "" } else { "s" }
                );
                c.state.reviews.export_preview = Some(plan);
                c.finish(false, status)
            },
        )
    }

    pub fn review_migration(&mut self, mod_ids: Vec<String>) -> Result<()> {
        let library = self.require_library(OPEN)?;
        self.state.reviews.migration_review = None;
        self.submit(
            "Hashing imported sources for owned copy",
            false,
            move |op| library.review_migration(&mod_ids, op),
            |c, review| {
                let status = format!(
                    "Reviewed {} sources ({} bytes). Confirm the copy; source folders will remain unchanged.",
                    grouped(review.sources.len()),
                    grouped(review.bytes)
                );
                c.state.reviews.migration_review = Some(review);
                c.finish(false, status)
            },
        )
    }

    pub fn migrate(&mut self) -> Result<()> {
        let library = self.require_library(OPEN)?;
        let Some(review) = self.state.reviews.migration_review.clone() else {
            return Err(Error::invalid("Review selected imported sources before copying."));
        };
        self.submit(
            "Copying reviewed sources into library ownership",
            false,
            move |op| library.migrate(&review, op),
            |c, copied| {
                c.state.reviews.migration_review = None;
                c.refresh()?;
                c.state.reviews.export_preview = None;
                c.finish(
                    false,
                    format!(
                        "Copied {} sources into owned library folders. All profile references and original sources were preserved.",
                        grouped(copied.len())
                    ),
                )
            },
        )
    }

    pub fn export(&mut self) -> Result<()> {
        let library = self.require_library(OPEN)?;
        let Some(plan) = self.state.reviews.export_preview.clone() else {
            return Err(Error::invalid("Preview the profile's file conflicts first."));
        };
        self.submit(
            "Staging profile export",
            false,
            move |op| library.export(&plan, op),
            |c, path| c.finish(false, format!("Profile staged successfully: {}", path.display())),
        )
    }

    pub fn inspect_files(&mut self, include_disabled: bool) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        self.state.indexes.file_index = None;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Indexing file providers",
            false,
            move |op| {
                let options = IndexOptions {
                    include_disabled,
                    ..IndexOptions::default()
                };
                conflicts::build_index(&owned.scope(), &profile, op, options)
            },
            |c, index| {
                let status = format!(
                    "Indexed {} loose-file paths. {} unavailable or unmanaged sources need review.",
                    grouped(index.files.len()),
                    grouped(index.issues.len())
                );
                c.state.indexes.file_index = Some(Arc::new(index));
                c.state.indexes.combined_index = None;
                c.finish(false, status)
            },
        )
    }

    /// With `metadata`, each plugin's header and masters are read too.
    pub fn inspect_plugins(&mut self, metadata: bool) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        let profile = self.profile_for_inventory()?;
        self.submit(
            if metadata { "Inspecting plugin details" } else { "Refreshing plugin inventory" },
            false,
            move |op| {
                let catalog = plugin_inventory::inventory(&owned.scope(), &profile, op)?;
                if !metadata {
                    return Ok(catalog);
                }
                let library = &owned.library;
                let reader = |path: &Path, game: &str, op: &crate::op::Op<'_>| {
                    plugin_inventory::cached_metadata(library, None, path, game, op)
                };
                plugin_inventory::inspect(&catalog, Some(&reader), op)
            },
            move |c, catalog| {
                let status = format!(
                    "{} plugin{} inventoried{}",
                    grouped(catalog.plugins.len()),
                    if catalog.plugins.len() == 1 { "" } else { "s" },
                    if metadata {
                        " with header/dependency details."
                    } else {
                        ". Inspect details before applying plugin changes."
                    }
                );
                c.state.indexes.plugin_catalog = Some(catalog);
                c.finish(false, status)
            },
        )
    }

    /// LOOT-sorts a plugin draft on the worker; `complete` receives the proposal (never saved here).
    pub fn sort_plugins_loot(
        &mut self,
        draft: crate::loot::Draft,
        refresh_masterlist: bool,
        complete: impl FnOnce(&mut Controller, crate::loot::Sorted) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        let profile = self.profile_for_inventory()?;
        self.submit(
            "Sorting plugins with LOOT",
            false,
            move |op| crate::loot::sort_profile(&owned.scope(), &profile, &draft, refresh_masterlist, op),
            move |c, sorted| {
                let status = format!("LOOT proposed {} position change(s). Review the draft, then Save load order.", sorted.moved);
                complete(c, sorted)?;
                c.finish(false, status)
            },
        )
    }

    pub fn inspect_archives(&mut self) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        let profile = self.profile_for_inventory()?;
        self.submit(
            "Inspecting archive member providers",
            false,
            move |op| archive_index::build(&owned.scope(), &profile, op, None, None),
            |c, index| {
                let status = format!(
                    "Inventoried {} archive containers and {} member paths. See archive activation/precedence limitations.",
                    grouped(index.archives.len()),
                    grouped(index.members.len())
                );
                c.state.indexes.archive_index = Some(Arc::new(index));
                c.state.indexes.combined_index = None;
                c.finish(false, status)
            },
        )
    }

    pub fn inspect_combined_data(&mut self) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        let profile = self.profile_for_inventory()?;
        let extensions = self.extensions.clone();
        self.submit(
            "Inspecting loose and archive providers",
            false,
            move |op| {
                let resolver = |path: &str, loose: Option<&conflicts::FileEntry>, archives: &[Arc<archive_index::Archive>], settings: &BTreeMap<String, String>, game: &str| {
                    extensions.resolve_archive(path, loose, archives, settings, game)
                };
                combined_data::build(&owned.scope(), &profile, op, None, Some(&resolver), None)
            },
            |c, index| {
                let status = format!(
                    "Read {} combined paths. Winners are profile load-plan predictions; unresolved precedence is marked.",
                    grouped(index.len())
                );
                let indexes = &mut c.state.indexes;
                indexes.file_index = Some(index.loose.clone());
                indexes.archive_index = Some(index.archives.clone());
                indexes.combined_index = Some(Arc::new(index));
                c.finish(false, status)
            },
        )
    }

    pub fn review_reference_removal(&mut self, mod_ids: Vec<String>) -> Result<()> {
        let library = self.require_library(OPEN)?;
        self.state.reviews.reference_review = None;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Reviewing local entry removal",
            false,
            move |op| reference_removal::review(&library, &profile, &mod_ids, op),
            |c, review| {
                c.state.reviews.reference_review = Some(review);
                c.finish(
                    false,
                    "Reviewed profile-local reference/separator removal. Source content is retained.",
                )
            },
        )
    }

    pub fn remove_references(&mut self) -> Result<()> {
        let library = self.require_library(OPEN)?;
        let plan = match &self.state.reviews.reference_review {
            Some(plan) if plan.profile_id == self.state.profile_id => plan.clone(),
            _ => return Err(Error::invalid("Review this profile's local entry removal first.")),
        };
        self.submit(
            "Removing reviewed local references",
            false,
            move |op| reference_removal::apply(&library, &plan, op),
            |c, ()| {
                c.finish(
                    true,
                    "Removed reviewed references/separators from this profile. Undo restores them; repeat imports preserve removal.",
                )
            },
        )
    }

    /// Saves a reviewed plugin order, activation and lock plan, and shows the saved state.
    pub fn apply_plugins(&mut self, plan: plugin_state::Review) -> Result<()> {
        let owned = self.owned_context(OPEN)?;
        self.submit(
            "Saving reviewed local plugin state",
            false,
            move |op| {
                let scope = owned.scope();
                plugin_inventory::apply(&scope, &plan, op)?;
                saved_catalog(&scope, &plan)
            },
            |c, catalog| {
                c.refresh()?;
                c.state.indexes.plugin_catalog = Some(catalog);
                c.finish(
                    false,
                    "Plugin activation and order saved in this local profile. Game and MO2 configuration files stay unchanged.",
                )
            },
        )
    }

    fn profile_for_inventory(&self) -> Result<String> {
        match self.state.profile_id.as_str() {
            "" => Err(Error::invalid(NO_PROFILE)),
            profile => Ok(profile.into()),
        }
    }
}

fn saved_catalog(scope: &Scope<'_>, plan: &plugin_state::Review) -> Result<Catalog> {
    let catalog = &plan.catalog;
    let known: BTreeMap<String, &Plugin> =
        catalog.plugins.iter().map(|p| (fold(&p.name), p)).collect();
    let plugins = plan
        .order
        .iter()
        .enumerate()
        .map(|(priority, name)| {
            let key = fold(name);
            let plugin = known
                .get(&key)
                .ok_or_else(|| Error::invalid("Reviewed plugin is missing."))?;
            Ok(Plugin {
                priority: priority as i64,
                enabled: plan.enabled.contains(&key),
                ..(*plugin).clone()
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Catalog {
        signature: scope.signature(&catalog.profile_id)?,
        locked: plan.locked.clone(),
        plugins,
        ..(**catalog).clone()
    })
}
