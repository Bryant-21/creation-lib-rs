use super::Controller;
use super::scoped::{Owned, atomically, grouped};
use crate::download_install;
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::library::ModChange;
use crate::mo2_migration;
use crate::op::Op;
use crate::plugin_inventory::Scope;
use crate::profile_backup::{self, ProfileHooks};
use crate::profile_state::{self, IniAction};
use crate::{organization, profile_recipes, target_sources};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The organization fields `bulk_organize` and `reorder` can change in one transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Organize {
    pub enabled: Option<bool>,
    pub group: Option<String>,
    pub priority: Option<i64>,
}

/// Bulk organization: guarded on both sides by the runtime check.
pub fn organize(
    library: &Library,
    profile: &str,
    mod_ids: Vec<String>,
    change: &Organize,
    expected: Option<&str>,
    op: &Op,
) -> Result<()> {
    library.runtime_write_guard()?;
    atomically(library, |connection| {
        organization::bulk(
            connection,
            profile,
            mod_ids,
            change.enabled,
            change.group.as_deref(),
            change.priority,
            expected,
            op,
        )
    })?;
    library.runtime_write_guard()
}

/// Gives `body` the hooks that read and write profile files through the selected launch target;
/// without a target the stored files are used as they are.
fn with_hooks<T>(
    scope: &Scope<'_>,
    connection: &Connection,
    body: impl FnOnce(&ProfileHooks<'_>) -> Result<T>,
) -> Result<T> {
    let view = scope.view();
    let target = view.target_id().unwrap_or("").to_owned();
    let read = |profile: &str, files: &Value| view.profile_files(connection, profile, files);
    let write = |profile: &str, files: &Value| view.write_profile_fields(connection, profile, files);
    let targeted = view.target_id().is_some();
    body(&ProfileHooks {
        target: &target,
        profile_files: targeted.then_some(&read as &dyn Fn(&str, &Value) -> Result<Value>),
        write_profile_fields: targeted.then_some(&write as &dyn Fn(&str, &Value) -> Result<()>),
    })
}

impl Controller {
    fn profile_library(&self) -> Result<Library> {
        self.require_library("Open a library first.")
    }

    fn selected_profile(&self) -> Result<(Library, String)> {
        let library = self.require_library("Select a local profile first.")?;
        match self.state.profile_id.as_str() {
            "" => Err(Error::invalid("Select a local profile first.")),
            profile => Ok((library, profile.into())),
        }
    }

    pub fn create_profile(&mut self, name: &str, clone: bool) -> Result<()> {
        let library = self.profile_library()?;
        let template = self.state.profile_id.clone();
        let source = if clone { template.clone() } else { String::new() };
        let name = name.to_owned();
        self.submit(
            "Creating profile",
            false,
            move |op| library.create_profile(&name, &source, &template, op),
            |c, profile| {
                c.state.profile_id = profile.id;
                c.finish(true, "Profile created.")
            },
        )
    }

    pub fn delete_profile(&mut self, profile_id: &str) -> Result<()> {
        let library = self.library.clone();
        let known = library.is_some() && self.state.profiles.iter().any(|p| p.id == profile_id);
        let Some(library) = library.filter(|_| known) else {
            return Err(Error::invalid("Select a local library profile to remove."));
        };
        let profile = profile_id.to_owned();
        self.submit(
            "Removing local profile metadata",
            false,
            move |op| library.delete_profile(&profile, op),
            |c, ()| {
                c.discard_install()?;
                c.state.reviews.export_preview = None;
                c.finish(
                    true,
                    "Local profile removed. Restore it from Profiles; MO2 folders stay unchanged.",
                )
            },
        )
    }

    pub fn restore_profile(&mut self, profile_id: &str) -> Result<()> {
        let library = self.profile_library()?;
        let profile = profile_id.to_owned();
        self.submit(
            "Restoring local profile metadata",
            false,
            {
                let profile = profile.clone();
                move |op| library.restore_profile(&profile, op)
            },
            move |c, ()| {
                c.state.profile_id = profile;
                c.finish(true, "Local profile restored.")
            },
        )
    }

    pub fn rename_profile(&mut self, name: &str) -> Result<()> {
        let (library, profile) = self.selected_profile()?;
        let name = name.to_owned();
        self.submit(
            "Renaming local profile",
            false,
            move |op| atomically(&library, |c| profile_state::rename(c, &profile, &name, op)),
            |c, ()| {
                c.finish(
                    true,
                    "Local profile renamed. Its stable identity and source folders stay unchanged.",
                )
            },
        )
    }

    /// `expected` is the INI as the editor loaded it (`null` when it did not exist).
    pub fn save_profile_ini(&mut self, name: &str, text: &str, expected: Value) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        let (name, text) = (name.to_owned(), text.to_owned());
        self.submit(
            "Saving local profile INI",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    let scope = owned.scope();
                    let view = scope.view();
                    if view.target_id().is_some() {
                        view.save_ini(connection, &profile, &name, &text, &expected, op)
                            .map(drop)
                    } else {
                        with_hooks(&scope, connection, |hooks| {
                            profile_state::edit(
                                connection, hooks, IniAction::Save, &profile, &name, &text, &expected, op,
                            )
                        })
                    }
                })
            },
            |c, ()| {
                c.finish(
                    true,
                    "Profile INI saved with a local metadata backup. Native launch will use the edited local settings.",
                )
            },
        )
    }

    pub fn restore_profile_ini(&mut self, name: &str, expected: Value) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        let name = name.to_owned();
        self.submit(
            "Restoring local INI snapshot",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_state::edit(
                            connection, hooks, IniAction::Restore, &profile, &name, "", &expected, op,
                        )
                    })
                })
            },
            |c, ()| {
                c.finish(
                    true,
                    "Previous local INI restored; the replaced snapshot remains available for recovery.",
                )
            },
        )
    }

    /// Backs up the selected MO2-imported profile, then replaces its mods, order, enabled states
    /// and plugin files with the current state of its MO2 profile.
    pub fn sync_mo2_profile(&mut self, source_mappings: BTreeMap<String, String>) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        let instance = self
            .state
            .profiles
            .iter()
            .find(|p| p.id == profile && !p.source.is_empty())
            .and_then(|p| p.files["_modbox_instance_id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| Error::invalid("Select a profile imported from MO2 first."))?;
        // The profile folder alone cannot locate a redirected instance; import stored its root.
        let source: String = owned.library.db(|db| {
            Ok(db.conn().query_row("SELECT source FROM instances WHERE id=?", [&instance], |r| r.get(0))?)
        })?;
        if source.is_empty() {
            return Err(Error::invalid("This profile's MO2 instance location is unknown; import the instance again."));
        }
        let source = PathBuf::from(source);
        self.submit(
            "Syncing profile from MO2",
            false,
            move |op| {
                op.report(None, &format!("Reading {}", source.display()));
                let (mut preview, _, _) =
                    mo2_migration::discover(&source, owned.library.root(), op.cancel, &source_mappings)?;
                mo2_migration::augment(&mut preview, op.cancel)?;
                if !preview.profiles.iter().any(|p| p.id == profile) {
                    return Err(Error::invalid(format!(
                        "This profile no longer exists in MO2 instance {}; nothing was changed.",
                        source.display()
                    )));
                }
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_backup::capture(connection, hooks, &profile, op)
                    })
                })?;
                let target = owned.target.as_ref().map(|t| t.target_id.as_str());
                owned.library.sync_mo2(&preview, &profile, target, op)
            },
            |c, _outcome| {
                c.finish(
                    true,
                    "Profile synced from MO2: mods, order, enabled states and plugin files now match the MO2 profile. The previous state was saved as a profile backup.",
                )
            },
        )
    }

    pub fn backup_profile(&mut self) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Backing up local profile metadata",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_backup::capture(connection, hooks, &profile, op)
                    })
                })
            },
            |c, _backup| {
                c.finish(
                    true,
                    "Local profile metadata backed up. Mod payloads were not scanned or copied.",
                )
            },
        )
    }

    pub fn export_recipe(&mut self) -> Result<()> {
        let (library, profile) = self.selected_profile()?;
        self.submit(
            "Exporting profile recipe",
            false,
            move |op| profile_recipes::export(&library, &profile, op),
            |c, path| {
                c.state.reviews.recipe_export = path.to_string_lossy().into_owned();
                c.finish(
                    false,
                    "Portable profile recipe exported into the owned exports folder. No payloads copied.",
                )
            },
        )
    }

    /// Reads a recipe file and proposes the mapping to local mods that identity already proves.
    pub fn inspect_recipe(&mut self, path: impl Into<PathBuf>) -> Result<()> {
        let library = self.profile_library()?;
        let profile = self.state.profile_id.clone();
        let path = path.into();
        let reviews = &mut self.state.reviews;
        reviews.recipe = None;
        reviews.recipe_plan = None;
        reviews.recipe_candidates.clear();
        self.submit(
            "Reading profile recipe",
            false,
            move |op| {
                let recipe = profile_recipes::read(&path, op.cancel)?;
                let suggestions = profile_recipes::suggestions(&library, &profile, &recipe)?;
                let candidates = profile_recipes::candidates(&library, &recipe.game)?;
                Ok((recipe, suggestions, candidates))
            },
            |c, (recipe, suggestions, candidates)| {
                let reviews = &mut c.state.reviews;
                reviews.recipe = Some(recipe);
                reviews.recipe_suggestions = suggestions;
                reviews.recipe_candidates = candidates;
                c.state.status =
                    "Recipe read. Map every payload to an existing local mod, then review a new profile."
                        .into();
                Ok(())
            },
        )
    }

    /// `mapping` sends each recipe entry id to the local mod that stands for it.
    pub fn review_recipe(&mut self, mapping: BTreeMap<String, String>, name: &str) -> Result<()> {
        let Some(recipe) = self.state.reviews.recipe.clone() else {
            return Err(Error::invalid("Read a profile recipe first."));
        };
        let (library, profile) = self.selected_profile()?;
        let name = name.to_owned();
        self.submit(
            "Reviewing profile recipe mapping",
            false,
            move |op| profile_recipes::review(&library, &profile, &recipe, &mapping, &name, op.cancel),
            |c, plan| {
                let status = if plan.existing {
                    "Existing transferred profile will be preserved."
                } else {
                    "Profile transfer reviewed. Confirm to create local metadata."
                };
                c.state.reviews.recipe_plan = Some(plan);
                c.finish(false, status)
            },
        )
    }

    pub fn apply_recipe(&mut self) -> Result<()> {
        let (library, profile) = self.selected_profile()?;
        let plan = match &self.state.reviews.recipe_plan {
            Some(plan) if plan.template == profile => plan.clone(),
            _ => return Err(Error::invalid("Review this profile transfer first.")),
        };
        self.submit(
            "Importing reviewed profile recipe",
            false,
            move |op| profile_recipes::apply(&library, &plan, op),
            |c, (profile, created)| {
                c.state.profile_id = profile;
                c.finish(
                    true,
                    if created {
                        "Transferred profile created; source profiles and mods remain intact."
                    } else {
                        "Repeated transfer preserved the existing local profile and its edits."
                    },
                )
            },
        )
    }

    pub fn review_profile_backup(&mut self, backup_id: &str) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        let backup = backup_id.to_owned();
        self.submit(
            "Reviewing profile metadata backup",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_backup::review(connection, hooks, &profile, &backup, op)
                    })
                })
            },
            |c, review| {
                c.state.reviews.profile_restore = Some(review);
                c.finish(false, "Review the local profile state before restoring this backup.")
            },
        )
    }

    pub fn restore_profile_backup(&mut self) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let Some(review) = self.state.reviews.profile_restore.clone() else {
            return Err(Error::invalid("Review a local profile backup first."));
        };
        self.submit(
            "Restoring reviewed profile metadata",
            false,
            move |op| {
                let plan = serde_json::to_value(&review)
                    .map_err(|e| Error::invalid(format!("Invalid backup review: {e}")))?;
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_backup::apply(
                            connection, hooks, &review.profile_id, &review.backup_id, &plan, op,
                        )
                    })
                })
            },
            |c, ()| {
                c.finish(
                    true,
                    "Local profile metadata restored. The previous state is retained as another backup.",
                )
            },
        )
    }

    pub fn remove_profile_backup(&mut self, backup_id: &str) -> Result<()> {
        let owned = self.owned_context("Open a library first.")?;
        let profile = self.state.profile_id.clone();
        let backup = backup_id.to_owned();
        self.submit(
            "Removing local metadata backup",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    with_hooks(&owned.scope(), connection, |hooks| {
                        profile_backup::remove(connection, hooks, &profile, &backup, op)
                    })
                })
            },
            |c, ()| c.finish(true, "Selected local metadata backup removed."),
        )
    }

    /// Changes one mod's organization. With a launch target selected, an enable-only change
    /// becomes a target-local override.
    pub fn customize(&mut self, mod_id: &str, change: ModChange) -> Result<()> {
        let enabled_only = change.group.is_none() && change.tags.is_none() && change.notes.is_none();
        if let (false, Some(enabled), true) = (self.state.target_id.is_empty(), change.enabled, enabled_only) {
            return self.set_target_enabled(vec![mod_id.into()], enabled);
        }
        let library = self.profile_library()?;
        let (profile, mod_id) = (self.state.profile_id.clone(), mod_id.to_owned());
        self.submit(
            "Saving organization",
            false,
            move |_| library.customize(&profile, &mod_id, &change),
            |c, ()| {
                c.refresh()?;
                c.state.reviews.export_preview = None;
                c.finish(false, "Organization saved to your library.")
            },
        )
    }

    pub fn reorder(&mut self, mod_id: &str, priority: i64) -> Result<()> {
        let library = self.profile_library()?;
        let (profile, mod_id) = (self.state.profile_id.clone(), mod_id.to_owned());
        self.submit(
            "Saving priority",
            false,
            move |op| {
                let change = Organize {
                    priority: Some(priority),
                    ..Organize::default()
                };
                organize(&library, &profile, vec![mod_id], &change, None, op)
            },
            |c, ()| {
                c.refresh()?;
                c.state.reviews.export_preview = None;
                c.finish(false, "Priority saved; higher priority wins file conflicts.")
            },
        )
    }

    pub fn bulk_organize(&mut self, mod_ids: Vec<String>, change: Organize) -> Result<()> {
        let only_enabled = change.group.is_none() && change.priority.is_none();
        if let (false, Some(enabled), true) = (self.state.target_id.is_empty(), change.enabled, only_enabled) {
            return self.set_target_enabled(mod_ids, enabled);
        }
        let library = self.profile_library()?;
        let profile = self.state.profile_id.clone();
        let count = mod_ids.len();
        self.submit(
            "Saving selected mod organization",
            false,
            move |op| organize(&library, &profile, mod_ids, &change, None, op),
            move |c, ()| {
                c.finish(
                    true,
                    format!("Saved organization for {} selected mods. Undo is available.", grouped(count)),
                )
            },
        )
    }

    pub fn set_target_enabled(&mut self, mod_ids: Vec<String>, enabled: bool) -> Result<()> {
        let library = self.profile_library()?;
        let (target, profile) = (self.state.target_id.clone(), self.state.profile_id.clone());
        self.submit(
            "Saving target-local enable overrides",
            false,
            move |op| {
                atomically(&library, |c| {
                    target_sources::set_enabled(c, &library, &target, &profile, &mod_ids, enabled, op)
                })
            },
            |c, ()| {
                c.finish(
                    true,
                    "Target-local enable overrides saved; shared profile priorities and other targets are unchanged. Reset through Mod source for this target.",
                )
            },
        )
    }

    pub fn undo_organization(&mut self) -> Result<()> {
        let library = self.profile_library()?;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Undoing local organization",
            false,
            move |op| atomically(&library, |c| organization::undo(c, &profile, op)),
            |c, ()| c.finish(true, "Previous local organization restored."),
        )
    }

    pub fn create_empty_mod(&mut self, name: &str, after: &str) -> Result<()> {
        let library = self.profile_library()?;
        let (profile, name, after) = (self.state.profile_id.clone(), name.to_owned(), after.to_owned());
        self.submit(
            "Creating empty mod",
            false,
            move |op| library.empty_mod(&profile, &name, &after, op),
            |c, id| {
                c.state.selected_id = id;
                c.finish(true, "Empty mod created. Open its folder to add files.")
            },
        )
    }

    pub fn create_group(&mut self, name: &str, group: &str) -> Result<()> {
        let library = self.profile_library()?;
        let (profile, name, group) = (self.state.profile_id.clone(), name.to_owned(), group.to_owned());
        self.submit(
            "Creating organization group",
            false,
            move |op| atomically(&library, |c| organization::separator(c, &profile, &name, &group, op)),
            |c, id| {
                c.state.selected_id = id;
                c.finish(true, "Organization group created.")
            },
        )
    }

    /// Freezes a downloaded (or imported) archive with the destinations it may update.
    pub fn review_download(
        &mut self,
        path: impl Into<PathBuf>,
        imported: bool,
    ) -> Result<()> {
        let owned: Owned = self.owned_context("Choose a local profile before installing a download.")?;
        let profile = self.state.profile_id.clone();
        if profile.is_empty() {
            return Err(Error::invalid("Choose a local profile before installing a download."));
        }
        self.state.reviews.download_review = None;
        let states = self.updates.states.clone();
        let path = path.into();
        self.submit(
            "Reviewing downloaded archive and local destinations",
            false,
            move |op| {
                atomically(&owned.library, |connection| {
                    download_install::capture(
                        &owned.scope().view(), connection, &profile, &path, imported, &states, op,
                    )
                })
            },
            |c, review| {
                c.state.reviews.download_review = Some(review);
                c.finish(
                    false,
                    "Choose a new mod or an explicit owned reinstall destination. Original MO2 archives and source mods stay in place.",
                )
            },
        )
    }
}
