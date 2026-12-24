use super::Controller;
use super::scoped::Owned;
use crate::error::{CommittedRecord, Error, Result};
use crate::library_runtime::Library;
use crate::save_backups::{self, Backup};
use crate::{backup_prune, overwrite, sessions};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverwriteChange {
    Clear,
    /// Moves only these files into a backup.
    ClearFiles(BTreeSet<String>),
    /// Copies the output into a new enabled owned mod of this name; the output stays.
    Copy(String),
}

enum Retained {
    Saves(Vec<Backup>),
    Overwrite(Vec<overwrite::Receipt>),
}

const CHOOSE_PROFILE: &str = "Choose a local profile first.";

impl Controller {
    /// The library an overwrite or retained-backup action works on: saves use the save view.
    fn overwrite_owned(&self, saves: bool) -> Result<(Owned, String)> {
        let owned = if saves {
            self.owned_saves(CHOOSE_PROFILE)?
        } else {
            self.owned_context(CHOOSE_PROFILE)?
        };
        match self.state.profile_id.as_str() {
            "" => Err(Error::invalid(CHOOSE_PROFILE)),
            profile => Ok((owned, profile.into())),
        }
    }

    /// The overwrite folder launches of the selected profile and launch target use.
    pub fn overwrite_root(&self) -> Result<PathBuf> {
        let (owned, profile) = self.overwrite_owned(false)?;
        overwrite::root(&owned.context(), &profile)
    }

    pub fn open_overwrite(&self) -> Result<()> {
        let folder = self.overwrite_root()?;
        std::fs::create_dir_all(&folder)?;
        crate::folder_actions::open(&folder, "Overwrite folder")
    }

    /// Deletes these finished launch folders; ones holding saves stay.
    pub fn remove_sessions(&mut self, ids: Vec<String>) -> Result<()> {
        let (owned, _) = self.overwrite_owned(false)?;
        let library = owned.context();
        self.submit(
            "Deleting past launches",
            false,
            move |_| {
                let removed = sessions::remove_finished(library.root(), &ids);
                removed.and_then(|()| sessions::finished(library.root()))
            },
            |c, left| {
                c.state.finished_sessions = left;
                c.finish(false, "Past launch folders deleted.")
            },
        )
    }

    pub fn inspect_overwrite(&mut self) -> Result<()> {
        let (owned, profile) = self.overwrite_owned(false)?;
        let library = owned.context();
        self.submit(
            "Reviewing owned runtime overwrite",
            false,
            move |op| {
                let mut review = overwrite::review(&library, &profile, op)?;
                overwrite::mark_hidden(&mut review, &owned.scope().snapshot(&profile, true)?.rows);
                Ok((review, overwrite::history(&library, &profile)?, sessions::finished(library.root())?))
            },
            |c, (review, history, finished)| {
                c.state.finished_sessions = finished;
                let reviews = &mut c.state.reviews;
                reviews.overwrite_review = Some(review);
                reviews.overwrite_restore = None;
                c.state.overwrite_history = history;
                c.finish(
                    false,
                    "Reviewed manager-owned runtime output and retained backups. MO2 overwrite is excluded from imports.",
                )
            },
        )
    }

    /// `kind` is `save` or `overwrite`; `backup_id` must be in the displayed inventory.
    pub fn review_retained_backup(&mut self, kind: &str, backup_id: &str) -> Result<()> {
        let (owned, profile) = self.overwrite_owned(kind == "save")?;
        let available = match kind {
            "save" => self
                .state
                .saves
                .save_backups
                .iter()
                .any(|b| b.id == backup_id && b.profile == profile),
            "overwrite" => self.state.overwrite_history.iter().any(|r| r.id == backup_id),
            _ => false,
        };
        if !available {
            return Err(Error::invalid("Refresh and select an owned retained backup first."));
        }
        self.state.reviews.retained_review = None;
        let (kind, backup_id) = (kind.to_owned(), backup_id.to_owned());
        let library = owned.context();
        self.submit(
            "Reviewing retained backup deletion",
            false,
            {
                let profile = profile.clone();
                move |op| backup_prune::review(&library, &kind, &profile, &backup_id, op)
            },
            move |c, review| {
                let saves = review.kind == "save";
                let current = c.overwrite_owned(saves).ok();
                if !current.is_some_and(|(current, selected)| current.same_as(&owned) && selected == profile) {
                    return Err(Error::invalid(
                        "The local profile changed during backup review. Review it again.",
                    ));
                }
                c.state.reviews.retained_review = Some(review);
                c.finish(
                    false,
                    "Reviewed one owned retained backup for permanent deletion. Acknowledgement is required.",
                )
            },
        )
    }

    pub fn remove_retained_backup(&mut self) -> Result<()> {
        let missing = || Error::invalid("Review this local profile's retained backup deletion first.");
        let plan = self.state.reviews.retained_review.clone().ok_or_else(missing)?;
        let saves = plan.kind == "save";
        let (owned, profile) = self.overwrite_owned(saves)?;
        if plan.profile_id != profile {
            return Err(missing());
        }
        let library = owned.context();
        self.submit(
            "Deleting reviewed retained backup",
            false,
            move |op| {
                backup_prune::remove(&library, &plan, op)?;
                read_back(&library, saves, &plan.profile_id, op)
            },
            move |c, retained| {
                c.state.reviews.retained_review = None;
                match retained {
                    Retained::Saves(backups) => {
                        c.state.saves.save_backups = backups;
                        c.state.reviews.save_transfer_plan = None;
                    }
                    Retained::Overwrite(history) => {
                        c.state.overwrite_history = history;
                        c.state.reviews.overwrite_restore = None;
                    }
                }
                c.finish(
                    false,
                    "Permanently deleted one reviewed owned retained backup. Current output, saves and other backups are intact.",
                )
            },
        )
    }

    pub fn change_overwrite(&mut self, change: OverwriteChange) -> Result<()> {
        let (owned, profile) = self.overwrite_owned(false)?;
        let plan = match &self.state.reviews.overwrite_review {
            Some(plan) if plan.profile_id == profile => plan.clone(),
            _ => return Err(Error::invalid("Review this profile's owned overwrite first.")),
        };
        let library = owned.context();
        let copying = matches!(change, OverwriteChange::Copy(_));
        let partial = matches!(change, OverwriteChange::ClearFiles(_));
        self.submit(
            if copying { "Copying owned overwrite to a mod" } else { "Backing up and clearing owned overwrite" },
            false,
            move |op| match change {
                OverwriteChange::Clear => overwrite::clear(&library, &plan, op),
                OverwriteChange::ClearFiles(paths) => overwrite::clear_files(&library, &plan, &paths, op),
                OverwriteChange::Copy(name) => overwrite::copy_mod(&library, &plan, &name, op),
            },
            move |c, result| {
                c.refresh()?;
                if copying {
                    c.state.selected_id = result;
                }
                c.finish(
                    false,
                    if copying {
                        "Copied generated output into an enabled owned mod; overwrite remains intact. Review it separately before clearing."
                    } else if partial {
                        "Selected files moved from Overwrite into a backup."
                    } else {
                        "Owned runtime overwrite cleared into a retained complete backup."
                    },
                )
            },
        )
    }

    pub fn review_overwrite_restore(&mut self, backup_id: &str) -> Result<()> {
        let (owned, profile) = self.overwrite_owned(false)?;
        let library = owned.context();
        let backup = backup_id.to_owned();
        self.submit(
            "Reviewing owned overwrite backup",
            false,
            {
                let backup = backup.clone();
                move |op| overwrite::review_restore(&library, &profile, &backup, op)
            },
            move |c, review| {
                c.state.reviews.overwrite_restore = Some((backup, review));
                c.finish(
                    false,
                    "Reviewed retained output. Restoration requires an empty owned overwrite folder.",
                )
            },
        )
    }

    pub fn restore_overwrite(&mut self) -> Result<()> {
        let (owned, profile) = self.overwrite_owned(false)?;
        let (backup, review) = match &self.state.reviews.overwrite_restore {
            Some((backup, review)) if review.profile_id == profile => (backup.clone(), review.clone()),
            _ => return Err(Error::invalid("Review this local profile's output backup first.")),
        };
        let library = owned.context();
        self.submit(
            "Restoring owned overwrite backup",
            false,
            move |op| overwrite::restore(&library, &backup, &review, op),
            |c, ()| {
                c.finish(true, "Restored the complete owned overwrite backup into an empty folder.")
            },
        )
    }
}

/// The deletion already committed: a failure to list what is left means the library must be
/// reopened, not that the deletion failed.
fn read_back(
    library: &Library,
    saves: bool,
    profile: &str,
    op: &crate::op::Op<'_>,
) -> Result<Retained> {
    let listed = if saves {
        save_backups::inventory(library, profile, op).map(Retained::Saves)
    } else {
        overwrite::history(library, profile).map(Retained::Overwrite)
    };
    listed.map_err(|error| match error {
        Error::Io(_) | Error::Invalid(_) | Error::Cancelled(_) => Error::Committed(CommittedRecord {
            mod_id: String::new(),
            kind: "backup-prune".into(),
        }),
        other => other,
    })
}
