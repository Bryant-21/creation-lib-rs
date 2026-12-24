use super::Controller;
use super::install::grouped;
use crate::error::{Error, Result};
use crate::instances;
use super::state::DeletedReimport;
use crate::library_runtime::{ImportOutcome, Library};
use crate::mo2_inspection::{self, ImportPreview};
use crate::mo2_migration::{self, DeletedProfiles, NEEDS_CONFIRMATION};
use crate::target_review::same_path;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn preferred(preview: &ImportPreview) -> &str {
    preview.configuration["game"]["selected_profile"].as_str().unwrap_or("")
}

impl Controller {
    pub fn inspect_mo2(&mut self, path: &Path, source_mappings: BTreeMap<String, String>) -> Result<()> {
        self.state.reviews.import_preview = None;
        let path = path.to_owned();
        self.submit(
            "Inspecting MO2 instance",
            false,
            move |op| mo2_inspection::inspect(&path, op.cancel, &source_mappings),
            |controller, preview| {
                controller.state.status = format!(
                    "Found {} profile{}. Review the import before adding them.",
                    grouped(preview.profiles.len()),
                    if preview.profiles.len() == 1 { "" } else { "s" }
                );
                controller.state.reviews.import_preview = Some(preview);
                Ok(())
            },
        )
    }

    pub fn migrate_mo2(
        &mut self,
        path: &Path,
        destination: &str,
        source_mappings: BTreeMap<String, String>,
        deleted: DeletedProfiles,
    ) -> Result<()> {
        self.assert_transfer_idle()?;
        if path.to_string_lossy().trim().is_empty() {
            return Err(Error::invalid("Choose an MO2 instance directory first."));
        }
        let target = self.resolve_destination(destination)?;
        let path = path.to_owned();
        self.state.reviews.deleted_reimport = None;
        self.submit(
            "Migrating MO2 instance",
            false,
            move |op| {
                mo2_migration::migrate(
                    &path,
                    &target,
                    &|destination, preview| Controller::validate_destination(destination, Some(preview)),
                    &|destination| Controller::prepare_library(destination, true).map(|(library, _)| library),
                    &source_mappings,
                    deleted,
                    op,
                )
            },
            |controller, result| {
                controller.accept_migration(&result)?;
                if result.state == NEEDS_CONFIRMATION {
                    controller.ask_deleted_reimport(result.retired_profiles.clone(), true);
                    return Ok(());
                }
                controller.state.status = format!(
                    "Import {}: {} source profiles, {} mod-folder references, {} unavailable.",
                    result.state,
                    result.original_profiles,
                    result.referenced.len(),
                    result.unavailable.len()
                ) + &left_deleted(&result.retired_profiles);
                Ok(())
            },
        )
    }

    fn ask_deleted_reimport(&mut self, profiles: Vec<String>, migrate: bool) {
        self.state.status = format!(
            "Nothing imported: {} {} deleted from this library. Choose whether to re-import or keep {}.",
            profiles.join(", "),
            if profiles.len() == 1 { "was" } else { "were" },
            if profiles.len() == 1 { "it deleted" } else { "them deleted" },
        );
        self.state.reviews.deleted_reimport = Some(DeletedReimport { profiles, migrate });
    }

    pub fn import_profiles(&mut self, selected: &[String], destination: &str, deleted: DeletedProfiles) -> Result<()> {
        let Some(preview) = self.state.reviews.import_preview.clone() else {
            return Err(Error::invalid("Inspect an MO2 instance first."));
        };
        let selected: BTreeSet<String> = selected.iter().cloned().collect();
        let known: BTreeSet<&str> = preview.profiles.iter().map(|p| p.id.as_str()).collect();
        if selected.is_empty() || !selected.iter().all(|id| known.contains(id.as_str())) {
            return Err(Error::invalid(
                "Select at least one profile from the current import preview.",
            ));
        }
        let target = self.resolve_destination(destination)?;
        let library = self.library.clone();
        let reuse = library.as_ref().is_some_and(|l| same_path(l.root(), &target));
        if !reuse {
            self.assert_transfer_idle()?;
        }
        Self::validate_destination(&target, Some(&preview))?;
        let (work_selected, work_target) = (selected.iter().cloned().collect::<Vec<_>>(), target.clone());
        let work_preview = preview.clone();
        self.state.reviews.deleted_reimport = None;
        self.submit(
            "Preparing destination and importing profiles",
            false,
            move |op| {
                op.check()?;
                op.report(None, &format!("Preparing library at {}", work_target.display()));
                let library = match library.filter(|_| reuse) {
                    Some(library) => library,
                    None => Self::prepare_library(&work_target, true)?.0,
                };
                op.check()?;
                let (ids, names): (Vec<_>, Vec<_>) = library
                    .deleted_profiles()?
                    .into_iter()
                    .filter(|p| work_selected.contains(&p.id))
                    .map(|p| (p.id, p.name))
                    .unzip();
                let replace = match deleted {
                    _ if ids.is_empty() => vec![],
                    DeletedProfiles::Ask => return Ok((library, None, names)),
                    DeletedProfiles::Replace => ids,
                    DeletedProfiles::Keep => vec![],
                };
                let kept = if replace.is_empty() { names } else { vec![] };
                match library.import_mo2_replacing(&work_preview, Some(&work_selected), false, &replace, op) {
                    Ok(outcome) => Ok((library, Some(outcome), kept)),
                    Err(Error::Io(error)) => Err(import_failed(&work_target, &error.to_string())),
                    Err(Error::Database(error)) => Err(import_failed(&work_target, &error.to_string())),
                    Err(error) => Err(error),
                }
            },
            move |controller, (library, outcome, deleted): (Library, Option<ImportOutcome>, Vec<String>)| {
                let Some(outcome) = outcome else {
                    controller.ask_deleted_reimport(deleted, false);
                    return Ok(());
                };
                controller.library = Some(library);
                if !reuse {
                    controller.discard_install()?;
                    controller.context_target = None;
                    controller.state.profile_id.clear();
                    controller.state.reviews.export_preview = None;
                }
                if outcome.imported > 0 || outcome.repaired > 0 || !reuse {
                    let wanted = preferred(&preview);
                    let mut choice: Option<&str> = None;
                    let mut matched = false;
                    for profile in &preview.profiles {
                        if selected.contains(&profile.id) {
                            choice.get_or_insert(&profile.id);
                            if !matched && profile.name == wanted {
                                choice = Some(&profile.id);
                                matched = true;
                            }
                        }
                    }
                    if let Some(choice) = choice {
                        controller.state.profile_id = choice.to_owned();
                    }
                }
                controller.refresh()?;
                let existing = selected.len().saturating_sub(outcome.imported + deleted.len());
                controller.state.status = format!(
                    "Imported {} new profiles; {} entries in the selected profile. Updated {} source mappings. Destination: {}. Mod files remain read-only references; existing organization was preserved.",
                    grouped(outcome.imported),
                    grouped(controller.state.rows.len()),
                    grouped(outcome.repaired),
                    target.display()
                ) + &if existing > 0 {
                    format!(" {} selected profile(s) were already in this library and were left unchanged.", grouped(existing))
                } else {
                    String::new()
                } + &left_deleted(&deleted);
                Ok(())
            },
        )
    }

    pub fn create_instance(
        &mut self,
        game_id: &str,
        game_root: &Path,
        destination: &str,
        name: &str,
    ) -> Result<()> {
        self.assert_transfer_idle()?;
        let target = self.resolve_destination(destination)?;
        instances::validate_root(game_id, game_root, &target)?;
        let current = self.library.clone();
        let (game_id, game_root, name) = (game_id.to_owned(), game_root.to_owned(), name.to_owned());
        self.submit(
            "Creating standalone instance",
            false,
            move |op| {
                let library = match current.filter(|l| l.root() == target) {
                    Some(library) => library,
                    None => Self::prepare_library(&target, true)?.0,
                };
                let profile = library.db(|db| {
                    db.immediate(|tx| {
                        let id = instances::create(tx, library.root(), &game_id, &game_root, &name, op)?;
                        library.runtime_write_guard()?;
                        Ok(id)
                    })
                })?;
                Ok((library, profile))
            },
            |controller, (library, profile)| {
                controller.library = Some(library);
                controller.context_target = None;
                controller.state.profile_id = profile;
                controller.refresh()?;
                controller.state.status =
                    "Standalone instance ready. Install a package or configure your local profile.".into();
                Ok(())
            },
        )
    }
}

fn left_deleted(profiles: &[String]) -> String {
    if profiles.is_empty() {
        return String::new();
    }
    format!(" Left deleted as chosen: {}.", profiles.join(", "))
}

fn import_failed(target: &Path, error: &str) -> Error {
    Error::invalid(format!(
        "Import into '{}' failed: {error}. Check permissions and available disk space. Uncommitted profile changes were rolled back; retry this destination or choose another.",
        target.display()
    ))
}
