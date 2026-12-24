mod common;
mod controller_support;
mod library_support;
mod retention_support;

use mod_manager::controller::{Controller, JobState, OverwriteChange};
use mod_manager::overwrite;
use std::path::Path;
use controller_support::*;

fn finish(c: &mut Controller) {
    settle(c);
    assert!(c.state.error.is_empty(), "{}", c.state.error);
    assert_eq!(c.state.job_state, JobState::Completed, "{}", c.state.status);
}

fn failure_of(c: &mut Controller) -> String {
    settle(c);
    assert_eq!(c.state.job_state, JobState::Failed, "{}", c.state.status);
    c.state.error.clone()
}

fn row(c: &Controller, name: &str) -> mod_manager::library::ModRow {
    c.state.rows.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no row {name}")).clone()
}

fn imported_controller(dir: &Path) -> Imported {
    imported(dir, common::make_mo2(dir))
}

fn owned_controller(owned: &library_support::Owned) -> Controller {
    let mut c = controller(owned.dir.path());
    c.library = Some(owned.library.clone());
    c.state.profile_id = owned.profile.clone();
    c.refresh().unwrap();
    c
}

#[test]
fn profile_lifecycle_rename_and_metadata_backup_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = imported_controller(dir.path());
    let c = &mut w.controller;
    let first = c.state.profile_id.clone();
    assert_eq!(c.state.profiles.len(), 2);

    c.create_profile("Clone", true).unwrap();
    finish(c);
    assert_ne!(c.state.profile_id, first);
    assert_eq!(c.state.profiles.len(), 3);
    assert_eq!(c.state.status, "Profile created.");
    assert_eq!(c.state.mod_count, 3, "a clone keeps the organization");

    c.rename_profile("Renamed").unwrap();
    finish(c);
    let current = |c: &Controller| c.state.profiles.iter().find(|p| p.id == c.state.profile_id).unwrap().name.clone();
    assert_eq!(current(c), "Renamed");

    c.backup_profile().unwrap();
    finish(c);
    assert_eq!(c.state.profile_backups.len(), 1);
    let backup = c.state.profile_backups[0]["id"].as_str().unwrap().to_owned();

    c.rename_profile("Changed").unwrap();
    finish(c);
    c.review_profile_backup(&backup).unwrap();
    finish(c);
    assert!(c.state.reviews.profile_restore.is_some());
    c.restore_profile_backup().unwrap();
    finish(c);
    assert_eq!(current(c), "Renamed");
    assert_eq!(c.state.profile_backups.len(), 2, "the replaced state is kept as a backup");
    assert!(c.state.reviews.profile_restore.is_none());

    c.remove_profile_backup(&backup).unwrap();
    finish(c);
    assert_eq!(c.state.profile_backups.len(), 1);
    c.review_profile_backup(&backup).unwrap();
    assert!(failure_of(c).contains("existing backup"));

    let removed = c.state.profile_id.clone();
    c.delete_profile(&removed).unwrap();
    finish(c);
    assert_eq!(c.state.profiles.len(), 2);
    assert_eq!(c.state.deleted_profiles.len(), 1);
    assert!(message(c.delete_profile("missing")).contains("Select a local library profile"));
    c.restore_profile(&removed).unwrap();
    finish(c);
    assert_eq!(c.state.profile_id, removed);
    assert_eq!(c.state.profiles.len(), 3);
}

#[test]
fn owned_uninstall_restore_and_recovery_backup_deletion() {
    let owned = library_support::setup_owned();
    let mut c = owned_controller(&owned);
    assert!(message(c.uninstall()).contains("Review the owned mod"));

    c.review_owned(&owned.mod_id).unwrap();
    finish(&mut c);
    assert_eq!(c.state.reviews.lifecycle_review.as_ref().unwrap().mod_id, owned.mod_id);
    c.uninstall().unwrap();
    finish(&mut c);
    assert!(c.state.rows.iter().all(|r| r.id != owned.mod_id));
    assert!(c.state.reviews.lifecycle_review.is_none());
    let entry = c.state.recovery_history[0].clone();

    c.review_restore(&entry.id).unwrap();
    finish(&mut c);
    assert!(c.state.reviews.restore_preview.is_some());
    c.restore().unwrap();
    finish(&mut c);
    assert_eq!(c.state.selected_id, owned.mod_id);
    assert!(c.state.rows.iter().any(|r| r.id == owned.mod_id));
    assert!(c.state.reviews.restore_preview.is_none());

    c.review_owned(&owned.mod_id).unwrap();
    finish(&mut c);
    c.uninstall().unwrap();
    finish(&mut c);
    let backups = c.state.recovery_history.len();
    let newest = c.state.recovery_history[0].id.clone();
    assert!(message(c.prune_backup()).contains("Review a recovery backup"));
    c.review_prune(&newest).unwrap();
    finish(&mut c);
    assert!(c.state.reviews.prune_review.is_some());
    c.prune_backup().unwrap();
    finish(&mut c);
    assert_eq!(c.state.recovery_history.len(), backups - 1);
    assert!(c.state.reviews.prune_review.is_none());
}

#[test]
fn overwrite_clear_copy_restore_and_retained_backup_deletion() {
    let owned = library_support::setup_owned();
    let mut c = owned_controller(&owned);
    let output = overwrite::root(&owned.library, &owned.profile).unwrap();
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(output.join("out.txt"), "generated").unwrap();
    assert!(message(c.change_overwrite(OverwriteChange::Clear)).contains("Review this profile's owned overwrite first."));

    c.inspect_overwrite().unwrap();
    finish(&mut c);
    assert_eq!(c.state.reviews.overwrite_review.as_ref().unwrap().files, 1);
    c.change_overwrite(OverwriteChange::Copy("Generated".into())).unwrap();
    finish(&mut c);
    assert_eq!(c.state.selected_id, row(&c, "Generated").id);
    assert!(output.join("out.txt").is_file(), "copying leaves the output in place");

    c.inspect_overwrite().unwrap();
    finish(&mut c);
    c.change_overwrite(OverwriteChange::Clear).unwrap();
    finish(&mut c);
    assert!(!output.join("out.txt").exists());
    c.inspect_overwrite().unwrap();
    finish(&mut c);
    assert_eq!(c.state.overwrite_history.len(), 1);
    let backup = c.state.overwrite_history[0].id.clone();

    c.review_overwrite_restore(&backup).unwrap();
    finish(&mut c);
    assert_eq!(c.state.reviews.overwrite_restore.as_ref().unwrap().0, backup);
    c.restore_overwrite().unwrap();
    finish(&mut c);
    assert_eq!(std::fs::read_to_string(output.join("out.txt")).unwrap(), "generated");

    assert!(message(c.review_retained_backup("overwrite", "missing")).contains("select an owned retained backup"));
    c.inspect_overwrite().unwrap();
    finish(&mut c);
    let backup = c.state.overwrite_history[0].id.clone();
    c.review_retained_backup("overwrite", &backup).unwrap();
    finish(&mut c);
    assert!(c.state.reviews.retained_review.is_some());
    c.remove_retained_backup().unwrap();
    finish(&mut c);
    assert!(c.state.reviews.retained_review.is_none());
    assert!(c.state.overwrite_history.iter().all(|r| r.id != backup));
    assert!(message(c.remove_retained_backup()).contains("Review this local profile's retained backup deletion first."));
}

#[test]
fn save_pairs_copy_into_other_profiles_and_restore_from_retained_backups() {
    let fixture = retention_support::saves_fixture();
    let mut c = controller(fixture.dir.path());
    c.library = Some(fixture.library.clone());
    c.state.profile_id = fixture.profile.clone();
    c.refresh().unwrap();
    let path = fixture.path.to_string_lossy().into_owned();
    assert!(message(c.review_save_copy(&path, &fixture.other)).contains("Refresh this local profile's displayed save inventory"));

    c.inspect_saves().unwrap();
    finish(&mut c);
    c.review_save_copy(&path, &fixture.other).unwrap();
    finish(&mut c);
    assert!(c.state.reviews.save_transfer_plan.is_some());
    c.apply_save_copy().unwrap();
    finish(&mut c);
    let copied = mod_manager::saves::owned_root(fixture.library.root(), &fixture.other).unwrap();
    assert!(copied.join("Fixture.fos").is_file() && copied.join("Fixture.f4se").is_file());
    assert!(c.state.indexes.save_index.is_none() && c.state.reviews.save_transfer_plan.is_none());

    c.inspect_saves().unwrap();
    finish(&mut c);
    c.review_save_copy(&path, "").unwrap();
    finish(&mut c);
    c.apply_save_copy().unwrap();
    finish(&mut c);
    c.inspect_save_backups().unwrap();
    finish(&mut c);
    assert_eq!(c.state.saves.save_backups.len(), 1);
    let backup = c.state.saves.save_backups[0].id.clone();

    std::fs::remove_file(&fixture.path).unwrap();
    std::fs::remove_file(fixture.path.with_extension("f4se")).unwrap();
    c.review_save_backup(&backup).unwrap();
    finish(&mut c);
    c.apply_save_copy().unwrap();
    finish(&mut c);
    assert!(fixture.path.is_file() && fixture.path.with_extension("f4se").is_file());

    assert!(message(c.review_save_backup("missing")).contains("Refresh and select an owned save backup"));
    c.review_retained_backup("save", &backup).unwrap();
    finish(&mut c);
    c.remove_retained_backup().unwrap();
    finish(&mut c);
    assert!(c.state.saves.save_backups.is_empty());
}
