use super::Controller;
use super::scoped::atomically;
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::{history_prune, metadata, organization, reference_sources, source_metadata};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameReview {
    pub profile_id: String,
    pub mod_id: String,
    pub name: String,
    pub expected: String,
}

/// A reviewed local mod field; `value` is the field as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldReview {
    pub library_id: String,
    pub profile_id: String,
    pub mod_id: String,
    pub field: String,
    pub value: String,
    pub expected: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupReview {
    pub library_id: String,
    pub profile_id: String,
    pub original: String,
    pub affected: usize,
    pub expected: String,
}

const OPEN: &str = "Open a library first.";

impl Controller {
    fn owned_library(&self) -> Result<Library> {
        self.require_library(OPEN)
    }

    pub fn review_owned(&mut self, mod_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        let reviews = &mut self.state.reviews;
        reviews.lifecycle_review = None;
        reviews.restore_preview = None;
        let mod_id = mod_id.to_owned();
        self.submit(
            "Reviewing owned content and profile references",
            false,
            move |op| library.review_owned(&mod_id, op),
            |c, review| {
                c.state.reviews.lifecycle_review = Some(review);
                c.finish(
                    false,
                    "Review affected profiles and file changes before uninstalling. All content will be retained in recovery history.",
                )
            },
        )
    }

    pub fn inspect_mod_name(&mut self, mod_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        self.state.reviews.name_review = None;
        let (profile, mod_id) = (self.state.profile_id.clone(), mod_id.to_owned());
        self.submit(
            "Reviewing mod display title",
            false,
            move |op| {
                let (name, expected) =
                    library.db(|db| metadata::name_review(db.conn(), &profile, &mod_id, op))?;
                Ok(NameReview { profile_id: profile, mod_id, name, expected })
            },
            |c, review| {
                c.state.reviews.name_review = Some(review);
                c.finish(false, "Display-title target reviewed. Source folders will remain intact.")
            },
        )
    }

    pub fn rename_mod_name(&mut self, name: &str) -> Result<()> {
        let plan = self.reviewed(|r| r.name_review.as_ref(), "Review this local mod title first.", |p| &p.profile_id)?;
        let library = self.owned_library()?;
        let name = name.to_owned();
        self.submit(
            "Saving mod display title",
            false,
            move |op| {
                let _lease = library.lock(false)?;
                let runtime = library.runtime_active()?;
                atomically(&library, |c| {
                    metadata::name_apply(c, &plan.profile_id, &plan.mod_id, &name, &plan.expected, runtime, op)
                })
            },
            |c, ()| {
                c.finish(true, "Shared display title saved. Source identity and folders are intact.")
            },
        )
    }

    pub fn review_reference_source(&mut self, mod_id: &str, source: &str) -> Result<()> {
        let library = self.owned_library()?;
        self.state.reviews.relink_review = None;
        let (profile, mod_id, source) =
            (self.state.profile_id.clone(), mod_id.to_owned(), source.to_owned());
        self.submit(
            "Reviewing referenced source inventory",
            false,
            move |op| {
                atomically(&library, |c| {
                    reference_sources::review(c, &library, &profile, &mod_id, &source, op)
                })
            },
            |c, review| {
                c.state.reviews.relink_review = Some(review);
                c.finish(false, "Source reviewed. Confirm mod identity, apply or cancel.")
            },
        )
    }

    pub fn relink_source(&mut self, accept_identity: bool) -> Result<()> {
        let plan = self.reviewed(
            |r| r.relink_review.as_ref(),
            "Review the referenced source for this profile first.",
            |p| &p.profile_id,
        )?;
        let library = self.owned_library()?;
        self.submit(
            "Relinking shared source metadata",
            false,
            move |op| {
                atomically(&library, |c| {
                    reference_sources::apply(c, &library, &plan, accept_identity, op)
                })
            },
            |c, ()| {
                c.finish(
                    true,
                    "Shared reference relinked. Source files remain intact; metadata Undo is available.",
                )
            },
        )
    }

    pub fn undo_source_relink(&mut self, mod_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        let (profile, mod_id) = (self.state.profile_id.clone(), mod_id.to_owned());
        self.submit(
            "Undoing reference source metadata",
            false,
            move |op| {
                atomically(&library, |c| reference_sources::undo(c, &library, &profile, &mod_id, op))
            },
            |c, ()| {
                c.finish(
                    true,
                    "Restored previous reference source metadata. Source folders remain intact.",
                )
            },
        )
    }

    pub fn inspect_mod_field(&mut self, mod_id: &str, field: &str) -> Result<()> {
        let library = self.owned_library()?;
        self.state.reviews.field_review = None;
        let (profile, mod_id, field) =
            (self.state.profile_id.clone(), mod_id.to_owned(), field.to_owned());
        self.submit(
            "Reviewing local mod field",
            false,
            move |op| {
                let (value, expected) =
                    library.db(|db| metadata::review(db.conn(), &profile, &mod_id, &field, op))?;
                Ok(FieldReview {
                    library_id: library.id().into(),
                    profile_id: profile,
                    mod_id,
                    field,
                    value,
                    expected,
                })
            },
            |c, review| {
                c.state.reviews.field_review = Some(review);
                c.finish(false, "Local field reviewed. Save or cancel its edit.")
            },
        )
    }

    /// `value` is the field's new text (the list fields take one entry per line).
    pub fn edit_mod_field(&mut self, value: &str) -> Result<()> {
        let plan = self.reviewed(|r| r.field_review.as_ref(), "Review this local mod field first.", |p| &p.profile_id)?;
        let library = self.owned_library()?;
        let value = json!(value);
        self.submit(
            "Saving local mod field",
            false,
            move |op| {
                library.runtime_write_guard()?;
                atomically(&library, |c| {
                    metadata::apply(
                        c, &plan.profile_id, &plan.mod_id, &plan.field, value, &plan.expected,
                        library.id(), &plan.library_id, op,
                    )
                })?;
                library.runtime_write_guard()
            },
            |c, ()| c.finish(true, "Local field saved. Source files remain intact."),
        )
    }

    pub fn review_source_metadata(&mut self, mod_id: &str, category_file: &str) -> Result<()> {
        let library = self.owned_library()?;
        self.state.reviews.source_metadata_review = None;
        let (profile, mod_id, file) =
            (self.state.profile_id.clone(), mod_id.to_owned(), category_file.to_owned());
        self.submit(
            "Reviewing referenced source metadata",
            false,
            move |op| source_metadata::review(&library, &profile, &mod_id, &file, op),
            |c, review| {
                c.state.reviews.source_metadata_review = Some(review);
                c.finish(false, "Source metadata reviewed. Choose individual fields to refresh.")
            },
        )
    }

    pub fn refresh_source_metadata(&mut self, selected: Vec<String>) -> Result<()> {
        let plan = self.reviewed(
            |r| r.source_metadata_review.as_ref(),
            "Review source metadata for this local profile first.",
            |p| &p.profile_id,
        )?;
        let library = self.owned_library()?;
        self.submit(
            "Refreshing selected source metadata",
            false,
            move |op| source_metadata::apply(&library, &plan, &selected, op),
            |c, ()| {
                c.finish(
                    true,
                    "Selected source fields refreshed across local profiles. Metadata Undo is available.",
                )
            },
        )
    }

    pub fn undo_source_metadata(&mut self, mod_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        let (profile, mod_id) = (self.state.profile_id.clone(), mod_id.to_owned());
        self.submit(
            "Undoing source metadata refresh",
            false,
            move |op| source_metadata::undo(&library, &profile, &mod_id, op),
            |c, ()| {
                c.finish(true, "Restored local values from before the source metadata refresh.")
            },
        )
    }

    pub fn inspect_group_name(&mut self, group: &str) -> Result<()> {
        let library = self.owned_library()?;
        self.state.reviews.group_review = None;
        let (profile, group) = (self.state.profile_id.clone(), group.to_owned());
        self.submit(
            "Reviewing local hierarchy",
            false,
            move |op| {
                let (affected, expected) = library
                    .db(|db| organization::group_review(db.conn(), &profile, &group, op))?;
                Ok(GroupReview {
                    library_id: library.id().into(),
                    profile_id: profile,
                    original: group,
                    affected,
                    expected,
                })
            },
            |c, review| {
                c.state.reviews.group_review = Some(review);
                c.finish(false, "Local hierarchy reviewed. Rename or cancel.")
            },
        )
    }

    pub fn rename_group(&mut self, replacement: &str) -> Result<()> {
        let plan = self.reviewed(|r| r.group_review.as_ref(), "Review this profile's group first.", |p| &p.profile_id)?;
        let library = self.owned_library()?;
        let replacement = replacement.to_owned();
        self.submit(
            "Renaming local hierarchy",
            false,
            move |op| {
                library.runtime_write_guard()?;
                atomically(&library, |c| {
                    organization::group_apply(
                        c, &plan.profile_id, &plan.original, &replacement, &plan.expected,
                        library.id(), &plan.library_id, op,
                    )
                })?;
                library.runtime_write_guard()
            },
            |c, ()| c.finish(true, "Local group and descendants renamed. Undo is available."),
        )
    }

    pub fn uninstall(&mut self) -> Result<()> {
        let review = match (&self.library, &self.state.reviews.lifecycle_review) {
            (Some(_), Some(review)) => review.clone(),
            _ => return Err(Error::invalid("Review the owned mod before uninstalling.")),
        };
        let library = self.owned_library()?;
        self.submit(
            "Uninstalling owned mod into recovery history",
            false,
            move |op| library.uninstall(&review, op),
            |c, _operation| {
                c.state.reviews.lifecycle_review = None;
                c.refresh()?;
                c.state.reviews.export_preview = None;
                c.finish(
                    false,
                    "Uninstalled from all profiles. A recoverable copy is available in Recovery.",
                )
            },
        )
    }

    pub fn review_restore(&mut self, operation_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        let reviews = &mut self.state.reviews;
        reviews.restore_preview = None;
        reviews.lifecycle_review = None;
        reviews.prune_review = None;
        let operation = operation_id.to_owned();
        self.submit(
            "Reviewing recovery entry",
            false,
            move |op| library.review_restore(&operation, op),
            |c, (entry, review)| {
                let reviews = &mut c.state.reviews;
                reviews.lifecycle_review = review.clone();
                reviews.restore_preview = Some((entry, review));
                c.finish(
                    false,
                    "Review restoration. An existing installed version will also be backed up.",
                )
            },
        )
    }

    pub fn restore(&mut self) -> Result<()> {
        let (entry, review) = match (&self.library, &self.state.reviews.restore_preview) {
            (Some(_), Some(preview)) => preview.clone(),
            _ => return Err(Error::invalid("Review a recovery entry before restoring.")),
        };
        let library = self.owned_library()?;
        self.submit(
            "Restoring owned content from recovery history",
            false,
            move |op| library.restore(&entry.id, review.as_ref(), Some(&entry.backup_token), op),
            |c, selected| {
                c.state.selected_id = selected;
                let reviews = &mut c.state.reviews;
                reviews.restore_preview = None;
                reviews.lifecycle_review = None;
                c.refresh()?;
                c.state.reviews.export_preview = None;
                c.finish(false, "Restored owned content. Existing backups were retained.")
            },
        )
    }

    pub fn review_prune(&mut self, operation_id: &str) -> Result<()> {
        let library = self.owned_library()?;
        let reviews = &mut self.state.reviews;
        reviews.prune_review = None;
        reviews.restore_preview = None;
        reviews.lifecycle_review = None;
        let operation = operation_id.to_owned();
        self.submit(
            "Reviewing recovery-backup deletion",
            false,
            move |op| history_prune::review(&library, &operation, op),
            |c, review| {
                c.state.reviews.prune_review = Some(review);
                c.finish(
                    false,
                    "Review permanent deletion of this one owned recovery backup. Installed mods stay intact.",
                )
            },
        )
    }

    pub fn prune_backup(&mut self) -> Result<()> {
        let plan = match (&self.library, &self.state.reviews.prune_review) {
            (Some(_), Some(plan)) => plan.clone(),
            _ => return Err(Error::invalid("Review a recovery backup before deleting it.")),
        };
        let library = self.owned_library()?;
        self.submit(
            "Deleting one reviewed recovery backup",
            false,
            move |op| history_prune::remove(&library, &plan, op),
            |c, _operation| {
                let reviews = &mut c.state.reviews;
                reviews.prune_review = None;
                reviews.restore_preview = None;
                reviews.lifecycle_review = None;
                c.finish(
                    true,
                    "Deleted the reviewed recovery backup. Installed mods and other retained content remain intact.",
                )
            },
        )
    }

    /// The open review picked by `pick`, provided it belongs to the selected profile.
    fn reviewed<T: Clone>(
        &self,
        pick: impl Fn(&super::Reviews) -> Option<&T>,
        message: &str,
        profile_of: impl Fn(&T) -> &String,
    ) -> Result<T> {
        match pick(&self.state.reviews) {
            Some(plan) if profile_of(plan) == &self.state.profile_id => Ok(plan.clone()),
            _ => Err(Error::invalid(message)),
        }
    }
}
