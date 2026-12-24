//! What the UI keeps of explicit save reads is bounded (`Recent`).

use super::scoped::{Owned, Recent, grouped};
use super::Controller;
use crate::error::{Error, Result};
use crate::plugin_inventory::{self, Scope};
use crate::runtime_windows::runtime_known_folder;
use crate::saves::{self, Save};
use crate::{archive_index, fs::reject_links, save_backups, save_inspection, save_transfer};
use std::path::{Path, PathBuf};

const HEADERS: usize = 32;
const INSPECTIONS: usize = 8;
const COMPARISONS: usize = 8;
const IMAGES: usize = 4;
const DOCUMENTS: &str = "FDD39AD0-238F-46AF-ADB4-6C85480369C7";
const CHOOSE_PROFILE: &str = "Choose a local profile first.";

fn profile_game(scope: &Scope<'_>, profile: &str) -> Result<String> {
    Ok(saves::game(&scope.snapshot(profile, false)?.profile.files))
}

/// Where the profile's owned saves live: the target's own folder unless it shares the library's.
fn owned_saves_root(owned: &Owned, profile: &str) -> Result<PathBuf> {
    if owned.target.is_none() {
        return saves::owned_root(owned.library.root(), profile);
    }
    let scope = owned.scope();
    owned.library.db(|db| scope.view().owned_save_root(db.conn(), profile))
}

impl Controller {
    /// A save of the displayed inventory; only Fallout 4 inventories can be inspected.
    pub fn selected_save(&self, path: &str, header: bool) -> Result<Save> {
        let index = self
            .state
            .indexes
            .save_index
            .as_ref()
            .filter(|i| i.profile_id == self.state.profile_id && i.game == "fallout4")
            .ok_or_else(|| {
                Error::invalid(if header {
                    "Refresh a Fallout 4 profile's owned save inventory first. Other header adapters remain unavailable."
                } else {
                    "Refresh this Fallout 4 profile's save inventory first."
                })
            })?;
        index.files.iter().find(|save| save.path == path).cloned().ok_or_else(|| {
            Error::invalid(if header {
                "Select an owned save from the current inventory."
            } else {
                "Select a save from the current inventory."
            })
        })
    }

    fn saves_profile(&self, owned: Owned, message: &str) -> Result<(Owned, String)> {
        match self.state.profile_id.as_str() {
            "" => Err(Error::invalid(message)),
            profile => Ok((owned, profile.into())),
        }
    }

    /// Shows a freshly read inventory and drops every cached read of the previous one.
    fn adopt_saves(&mut self, index: saves::Index, keep_plan: bool, status: String) -> Result<()> {
        let saves = &mut self.state.saves;
        saves.save_details = Recent::default();
        saves.save_inspections = Recent::default();
        saves.save_comparisons = Recent::default();
        saves.save_images = Recent::default();
        self.state.indexes.save_index = Some(index);
        if !keep_plan {
            self.state.reviews.save_transfer_plan = None;
        }
        self.finish(false, status)
    }

    pub fn inspect_saves(&mut self) -> Result<()> {
        let (owned, profile) =
            self.saves_profile(self.owned_saves(CHOOSE_PROFILE)?, CHOOSE_PROFILE)?;
        self.submit(
            "Reading owned save inventory",
            false,
            move |op| {
                let game = profile_game(&owned.scope(), &profile)?;
                let root = owned_saves_root(&owned, &profile)?;
                saves::inventory(&profile, &game, &root, false, op)
            },
            |c, index| {
                let status = format!(
                    "Indexed {} owned saves. Header inspection is separate.",
                    grouped(index.files.len())
                );
                c.adopt_saves(index, true, status)
            },
        )
    }

    /// Reads another folder's saves without touching them; copies go into owned folders.
    pub fn inspect_source_saves(&mut self, folder: impl AsRef<Path>) -> Result<()> {
        let (owned, profile) =
            self.saves_profile(self.owned_saves(CHOOSE_PROFILE)?, CHOOSE_PROFILE)?;
        let folder = folder.as_ref().to_path_buf();
        self.submit(
            "Reading selected source save folder",
            false,
            move |op| {
                let game = profile_game(&owned.scope(), &profile)?;
                let root = saves::external_root(&folder)?;
                saves::inventory(&profile, &game, &root, true, op)
            },
            |c, index| {
                let status = format!(
                    "Indexed {} source saves read only. Copies go into owned library folders.",
                    grouped(index.files.len())
                );
                c.adopt_saves(index, false, status)
            },
        )
    }

    pub fn inspect_global_saves(&mut self) -> Result<()> {
        let message = "Choose a local Fallout 4 profile first.";
        let (owned, profile) = self.saves_profile(self.owned_context(message)?, message)?;
        let started = owned.clone();
        let reading = profile.clone();
        self.submit(
            "Reading default global FO4 saves",
            false,
            move |op| {
                let scope = owned.scope();
                let documents = PathBuf::from(runtime_known_folder(DOCUMENTS)?);
                saves::global_inventory(&profile, &|| profile_game(&scope, &profile), &documents, op)
            },
            move |c, index| {
                let unchanged = c.owned_context("").is_ok_and(|now| now.same_as(&started))
                    && c.state.profile_id == reading;
                if !unchanged {
                    return Err(Error::invalid(
                        "The local profile changed during global save discovery. Select it again.",
                    ));
                }
                let status = format!(
                    "Read {} default global FO4 saves without changing them. Use Browse for customized locations.",
                    grouped(index.files.len())
                );
                c.adopt_saves(index, false, status)
            },
        )
    }

    pub fn inspect_save_backups(&mut self) -> Result<()> {
        let (owned, profile) =
            self.saves_profile(self.owned_saves(CHOOSE_PROFILE)?, CHOOSE_PROFILE)?;
        let library = owned.context();
        self.submit(
            "Reading owned save backups",
            false,
            move |op| save_backups::inventory(&library, &profile, op),
            |c, backups| {
                let status = format!(
                    "Read {} retained owned save backup receipts. Restore checks their bytes separately.",
                    grouped(backups.len())
                );
                c.state.saves.save_backups = backups;
                c.state.reviews.save_transfer_plan = None;
                c.finish(false, status)
            },
        )
    }

    /// Reviews copying a displayed save and its companion into `target_profile`; empty retains
    /// the pair as an owned backup instead.
    pub fn review_save_copy(&mut self, path: &str, target_profile: &str) -> Result<()> {
        let (owned, profile) = self.saves_profile(
            self.owned_saves("Refresh this local profile's displayed save inventory first.")?,
            "Refresh this local profile's displayed save inventory first.",
        )?;
        let index = match &self.state.indexes.save_index {
            Some(index) if index.profile_id == profile => index.clone(),
            _ => {
                return Err(Error::invalid(
                    "Refresh this local profile's displayed save inventory first.",
                ));
            }
        };
        self.state.reviews.save_transfer_plan = None;
        let library = owned.context();
        let (path, target) = (path.to_owned(), target_profile.to_owned());
        self.submit(
            "Reviewing save and companion",
            false,
            move |op| save_transfer::review(&library, &index, &path, &target, op.cancel),
            |c, plan| {
                c.state.reviews.save_transfer_plan = Some(plan);
                c.finish(
                    false,
                    "Reviewed save copy. Confirm it before creating owned destination files.",
                )
            },
        )
    }

    pub fn apply_save_copy(&mut self) -> Result<()> {
        let owned = self.owned_saves("Review this profile's owned save copy first.")?;
        let plan = match &self.state.reviews.save_transfer_plan {
            Some(plan) if plan.source_profile == self.state.profile_id => plan.clone(),
            _ => return Err(Error::invalid("Review this profile's owned save copy first.")),
        };
        let library = owned.context();
        self.submit(
            "Copying reviewed owned save pair",
            false,
            move |op| save_transfer::apply(&library, &plan, op),
            |c, destination| {
                c.state.reviews.save_transfer_plan = None;
                c.state.indexes.save_index = None;
                c.state.saves.save_details = Recent::default();
                c.finish(
                    false,
                    format!(
                        "Copied owned save pair to {}. Plugin compatibility remains unverified.",
                        destination.display()
                    ),
                )
            },
        )
    }

    pub fn review_save_backup(&mut self, backup_id: &str) -> Result<()> {
        let profile = self.state.profile_id.clone();
        let message = "Refresh and select an owned save backup for this profile first.";
        let owned = self.owned_saves(message)?;
        if !self
            .state
            .saves
            .save_backups
            .iter()
            .any(|b| b.id == backup_id && b.profile == profile)
        {
            return Err(Error::invalid(message));
        }
        self.state.reviews.save_transfer_plan = None;
        let library = owned.context();
        let backup = backup_id.to_owned();
        self.submit(
            "Reviewing save backup restore",
            false,
            move |op| save_backups::review(&library, &profile, &backup, &profile, op.cancel),
            |c, plan| {
                c.state.reviews.save_transfer_plan = Some(plan);
                c.finish(
                    false,
                    "Reviewed retained save pair. Restore creates new owned files and preserves the backup.",
                )
            },
        )
    }

    pub fn inspect_save_header(&mut self, path: &str) -> Result<()> {
        let save = self.selected_save(path, true)?;
        let path = path.to_owned();
        self.submit(
            "Inspecting owned save header",
            false,
            move |op| saves::header(&save, op.cancel),
            move |c, header| {
                c.state.saves.save_details.remember(&path, header, HEADERS);
                c.finish(
                    false,
                    "Read basic Fallout 4 save header. Plugin compatibility remains unverified.",
                )
            },
        )
    }

    pub fn inspect_save_plugins(&mut self, path: &str) -> Result<()> {
        let save = self.selected_save(path, false)?;
        let extensions = self.extensions.clone();
        let path = path.to_owned();
        self.submit(
            "Inspecting save plugin tables",
            false,
            move |op| extensions.inspect_save("fo4", &save, op),
            move |c, inspection| {
                let saves = &mut c.state.saves;
                let basic = inspection.basic.clone();
                let mut dropped = saves.save_inspections.remember(&path, inspection, INSPECTIONS);
                saves.save_details.remember(&path, basic, HEADERS);
                dropped.push(path);
                for key in dropped {
                    saves.save_comparisons.remove(&key);
                    saves.save_images.remove(&key);
                }
                c.finish(
                    false,
                    "Read FO4 regular/light plugin tables. Compare explicitly; save-body validity remains unverified.",
                )
            },
        )
    }

    pub fn preview_save_screenshot(&mut self, path: &str) -> Result<()> {
        self.selected_save(path, false)?;
        let inspection = self.state.saves.save_inspections.get(path).cloned().ok_or_else(|| {
            Error::invalid("Inspect this save's metadata before previewing its screenshot.")
        })?;
        let path = path.to_owned();
        self.submit(
            "Reading inspected save screenshot",
            false,
            move |op| save_inspection::screenshot(&inspection, op.cancel),
            move |c, image| {
                c.state.saves.save_images.remember(&path, image, IMAGES);
                c.finish(
                    false,
                    "Read bounded FO4 screenshot preview; save and companion were not changed.",
                )
            },
        )
    }

    /// Compares the saved plugin table of `path` with the one of `other`.
    pub fn compare_save_to(&mut self, path: &str, other: &str) -> Result<()> {
        self.selected_save(path, false)?;
        let saved = self.state.saves.save_inspections.get(path).cloned();
        let other_save = self.selected_save(other, false)?;
        let Some(saved) = saved.filter(|_| path != other) else {
            return Err(Error::invalid("Inspect this save and choose a different comparison save."));
        };
        let extensions = self.extensions.clone();
        let path = path.to_owned();
        self.submit(
            "Comparing two saved plugin tables",
            false,
            move |op| {
                let other = extensions.inspect_save("fo4", &other_save, op)?;
                save_inspection::compare_saved(&saved, &other, op.cancel)
            },
            move |c, comparison| {
                c.state.saves.save_comparisons.remember(&path, comparison, COMPARISONS);
                c.finish(false, "Compared two save plugin tables. Neither file was changed.")
            },
        )
    }

    /// Compares the saved plugin table of `path` with the selected profile's current plugins.
    pub fn compare_save_profile(&mut self, path: &str) -> Result<()> {
        let message = "Open a library first.";
        let (owned, profile) = self.saves_profile(self.owned_context(message)?, message)?;
        self.selected_save(path, false)?;
        let saved = self
            .state
            .saves
            .save_inspections
            .get(path)
            .cloned()
            .ok_or_else(|| Error::invalid("Inspect this save's plugin table first."))?;
        let path = path.to_owned();
        self.submit(
            "Comparing save with local plugins",
            false,
            move |op| {
                save_inspection::validate(&saved, op.cancel)?;
                let scope = owned.scope();
                let library = &owned.library;
                let reader = |path: &Path, game: &str, op: &crate::op::Op<'_>| {
                    plugin_inventory::cached_metadata(library, None, path, game, op)
                };
                let catalog = plugin_inventory::inspect(
                    &plugin_inventory::inventory(&scope, &profile, op)?,
                    Some(&reader),
                    op,
                )?;
                let providers = |catalog| archive_index::plugin_signature(catalog);
                if providers(&plugin_inventory::inventory(&scope, &profile, op)?)
                    != providers(&catalog)
                {
                    return Err(Error::invalid(
                        "Plugin providers or activation changed during save comparison. Refresh it.",
                    ));
                }
                if scope.signature(&profile)? != catalog.signature {
                    return Err(Error::invalid(
                        "Profile changed during save comparison. Refresh and compare again.",
                    ));
                }
                for plugin in &catalog.plugins {
                    op.check()?;
                    if !plugin.path.is_empty() {
                        let file = Path::new(&plugin.path);
                        reject_links(file)?;
                        if Some(archive_index::source_stamp(file)?) != plugin.fingerprint {
                            return Err(Error::invalid(
                                "Plugin changed during save comparison. Refresh and compare again.",
                            ));
                        }
                    }
                }
                let catalog = serde_json::to_value(&catalog)
                    .map_err(|e| Error::invalid(format!("Invalid plugin inventory: {e}")))?;
                save_inspection::compare_profile(&saved, &catalog, op.cancel)
            },
            move |c, comparison| {
                c.state.saves.save_comparisons.remember(&path, comparison, COMPARISONS);
                c.finish(
                    false,
                    "Compared saved plugins with the current local profile. Differences are metadata warnings.",
                )
            },
        )
    }
}
