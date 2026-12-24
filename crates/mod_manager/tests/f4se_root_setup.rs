//! Root placement operates only on generated inert game/package fixtures.

mod common;
#[path = "pe_package_support/mod.rs"]
mod support;

use mod_manager::error::{Error, Result};
use mod_manager::f4se_root_setup::{self as roots, Processes};
use mod_manager::f4se_setup;
use mod_manager::library::Library;
use mod_manager::library_runtime::RecoveryEntry;
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, Checkpoint, NoProgress, Op};
use mod_manager::target_review::{self, TargetRequest};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use support::*;

const IDLE: Processes<'static> = &no_processes;

fn review(world: &World) -> roots::Review {
    roots::review(&world.library, &world.id, IDLE, &Op::none()).unwrap()
}

fn apply(world: &World, plan: &roots::Review) -> Result<mod_manager::target_settings::Target> {
    roots::apply(&world.library, plan, true, IDLE, &Op::none())
}

fn review_restore(world: &World) -> roots::Review {
    roots::review_restore(&world.library, &world.id, "", IDLE, &Op::none()).unwrap()
}

fn restore(
    library: &Library,
    plan: &roots::Review,
) -> Result<mod_manager::target_settings::Target> {
    roots::restore(library, plan, true, IDLE, &Op::none())
}

fn history(world: &World) -> Vec<roots::Receipt> {
    roots::history(&world.library, &world.id).unwrap()
}

fn owner_root(world: &World) -> PathBuf {
    world.library.root().join(".launch-targets").join(&world.id)
}

fn lock(world: &World) -> PathBuf {
    world.game.join(roots::LOCK)
}

fn without_lock(mut found: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    found.remove(roots::LOCK);
    found
}

fn report(library: &Library) -> Vec<String> {
    Library::open(library.root(), false)
        .unwrap()
        .1
        .into_iter()
        .filter_map(|entry| match entry {
            RecoveryEntry::Message(text) => Some(text),
            RecoveryEntry::Record(_) => None,
        })
        .collect()
}

#[test]
fn standard_bootstrap_three_builds_review_ack_repeat_reopen_restore() {
    for build in [[1, 10, 163, 0], [1, 10, 984, 0], [1, 11, 240, 0]] {
        let (world, _) = prepared(build);
        let game = &world.game;
        image(&game.join("f4se_loader.exe"), "", b"", Some([0, 1, 0, 0]));
        std::fs::write(
            game.join("f4se_steam_loader.dll"),
            b"custom legacy file retained for newer release",
        )
        .unwrap();
        std::fs::write(game.join("Data/custom.asset"), b"game Data preserved").unwrap();
        let source = world.root().join("source mods");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("marker.txt"), b"referenced, not copied").unwrap();
        let before = files(game);
        let original = world.target();
        let plan = review(&world);
        assert_eq!(plan.files.len(), if build[..3] == [1, 10, 163] { 3 } else { 2 });
        let refused = roots::apply(&world.library, &plan, false, IDLE, &Op::none());
        assert!(message(refused).contains("Acknowledge"));
        assert_eq!(files(game), before);
        let target = apply(&world, &plan).unwrap();
        assert_eq!(target.binary, game.join("f4se_loader.exe").to_string_lossy());
        assert_eq!(target.f4se["route"], "game-root");
        f4se_setup::validate_ready(&target, &Op::none(), Some(&owner_root(&world))).unwrap();
        assert_eq!(target.f4se["data"], original.f4se["data"]);
        let snapshot = world
            .library
            .db(|db| {
                mod_manager::target_profiles::snapshot(db.conn(), &world.id, &world.profile, false)
            })
            .unwrap();
        assert_eq!(snapshot[1][0]["source"], target.f4se["data"]);
        assert!(!game.join("Data/Scripts").exists());
        assert_eq!(
            std::fs::read(game.join("Data/custom.asset")).unwrap(),
            b"game Data preserved"
        );
        assert_eq!(
            std::fs::read(source.join("marker.txt")).unwrap(),
            b"referenced, not copied"
        );
        assert_eq!(history(&world).len(), 1);
        assert!(!lock(&world).exists());
        let repeated = review(&world);
        assert!(repeated.files.is_empty());
        assert_eq!(apply(&world, &repeated).unwrap(), target);
        let (reopened, _) = Library::open(world.library.root(), false).unwrap();
        let plan = roots::review_restore(&reopened, &world.id, "", IDLE, &Op::none()).unwrap();
        let refused = roots::restore(&reopened, &plan, false, IDLE, &Op::none());
        assert!(message(refused).contains("Acknowledge"));
        let restored = restore(&reopened, &plan).unwrap();
        assert_eq!(restored, original);
        assert_eq!(files(game), before);
        assert_eq!(history(&world)[0].state, "restored");
        assert!(!lock(&world).exists());
    }
}

/// Fails (or cancels) when one root phase is reached.
struct Phase<'a> {
    name: String,
    cancel: &'a CancelToken,
    cancelling: bool,
}

impl Checkpoint for Phase<'_> {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.name {
            if self.cancelling {
                self.cancel.cancel();
            } else {
                return Err(Error::Io(std::io::Error::other("generated root failure")));
            }
        }
        Ok(())
    }
}

#[test]
fn cancelled_failed_install_rolls_back_every_root_component() {
    for fault in [
        "pre-cancel",
        "copy-cancel",
        "copy-failure",
        "publish-cancel",
        "publish-failure",
    ] {
        let (world, _) = prepared([1, 10, 163, 0]);
        std::fs::write(world.game.join("f4se_loader.exe"), b"custom old loader").unwrap();
        let original = files(&world.game);
        let target = world.target();
        let plan = review(&world);
        let cancel = CancelToken::new();
        if fault == "pre-cancel" {
            cancel.cancel();
        }
        let phase = Phase {
            name: format!(
                "f4se_root_setup.{}",
                if fault.starts_with("copy") { "installed-file" } else { "before-publish" }
            ),
            cancel: &cancel,
            cancelling: fault.ends_with("cancel"),
        };
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint: &phase,
        };
        assert!(roots::apply(&world.library, &plan, true, IDLE, &op).is_err(), "{fault}");
        assert_eq!(files(&world.game), original, "{fault}");
        assert_eq!(world.target(), target, "{fault}");
        assert!(history(&world).iter().all(|item| item.state == "rolled-back"), "{fault}");
        assert!(!lock(&world).exists(), "{fault}");
    }
}

#[test]
fn stale_setup_review_refuses_any_root_write() {
    for change in ["destination", "exe", "target", "stage"] {
        let (world, _) = prepared([1, 10, 163, 0]);
        let plan = review(&world);
        match change {
            "destination" => std::fs::write(world.game.join("f4se_loader.exe"), b"later custom").unwrap(),
            "exe" => {
                image(&world.game.join("Fallout4.exe"), "", b"", Some([1, 10, 984, 0]));
            }
            "stage" => {
                let stage = PathBuf::from(world.target().f4se["stage"].as_str().unwrap());
                std::fs::write(stage.join("Data/Scripts/F4SE.pex"), b"later source").unwrap();
            }
            _ => {
                let mut record = json!(world.target());
                record["arguments"] = "-later".into();
                world
                    .library
                    .db(|db| {
                        db.conn().execute(
                            "UPDATE launch_targets SET record=? WHERE id=?",
                            rusqlite::params![record.to_string(), world.id],
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
        }
        let before = files(&world.game);
        assert!(apply(&world, &plan).is_err(), "{change}");
        assert_eq!(files(&world.game), before, "{change}");
    }
}

/// Unwinds when the phase is reached, leaving the game folder as an abrupt exit would.
struct Crash(&'static str);

impl Checkpoint for Crash {
    fn hit(&self, name: &str) -> Result<()> {
        if name == format!("f4se_root_setup.{}", self.0) {
            panic!("generated crash");
        }
        Ok(())
    }
}

#[test]
fn crash_requires_explicit_recovery_and_preserves_sources() {
    for phase in ["before-copy", "installed-file", "before-publish", "restore-file"] {
        let (world, _) = prepared([1, 10, 163, 0]);
        std::fs::write(world.game.join("f4se_loader.exe"), b"custom before crash").unwrap();
        let original = files(&world.game);
        if phase == "restore-file" {
            apply(&world, &review(&world)).unwrap();
        }
        let crash = Crash(phase);
        let cancel = CancelToken::new();
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint: &crash,
        };
        let crashed = catch_unwind(AssertUnwindSafe(|| {
            if phase == "restore-file" {
                roots::restore(&world.library, &review_restore(&world), true, IDLE, &op)
            } else {
                roots::apply(&world.library, &review(&world), true, IDLE, &op)
            }
        }));
        assert!(crashed.is_err(), "{phase}");
        let interrupted = files(&world.game);
        assert!(lock(&world).exists(), "{phase}");
        let found = report(&world.library);
        assert_eq!(files(&world.game), interrupted, "reopening never writes to a game: {phase}");
        assert!(found.iter().any(|text| text.to_lowercase().contains("root")), "{phase}: {found:?}");
        let restored = restore(&world.library, &review_restore(&world)).unwrap();
        assert_eq!(files(&world.game), original, "{phase}");
        assert!(!restored.root_setup(), "{phase}");
    }
}

#[test]
fn restore_refuses_unrelated_changes_and_preserves_backup() {
    for change in ["root", "backup", "review", "foreign-lock"] {
        let (world, _) = prepared([1, 10, 163, 0]);
        std::fs::write(world.game.join("f4se_loader.exe"), b"custom before").unwrap();
        let target = apply(&world, &review(&world)).unwrap();
        let plan = review_restore(&world);
        match change {
            "root" | "review" => {
                std::fs::write(world.game.join("f4se_loader.exe"), b"other user's new component").unwrap()
            }
            "backup" => {
                let backup = roots::base(&world.library, &world.id)
                    .unwrap()
                    .join(target.f4se["root_setup"].as_str().unwrap())
                    .join("backup/f4se_loader.exe");
                std::fs::write(backup, b"tampered backup").unwrap();
            }
            _ => std::fs::write(lock(&world), br#"0{"id":"foreign"}"#).unwrap(),
        }
        let before = files(&world.game);
        assert!(restore(&world.library, &plan).is_err(), "{change}");
        if change == "backup" {
            assert_eq!(without_lock(files(&world.game)), without_lock(before), "{change}");
        } else {
            assert_eq!(files(&world.game), before, "{change}");
        }
    }
}

#[test]
fn active_process_pending_lock_edit_and_reprepare_are_blocked() {
    let (world, archive) = prepared([1, 10, 163, 0]);
    let busy = || Ok(["fallout4.exe".to_owned()].into_iter().collect());
    let text = message(roots::review(&world.library, &world.id, &busy, &Op::none()));
    assert!(text.contains("Close all"), "{text}");
    let target = apply(&world, &review(&world)).unwrap();
    let text = message(f4se_setup::prepare(
        &world.library,
        &world.id,
        &f4se_setup::Acquire {
            archive: Some(&archive),
            ..Default::default()
        },
        &Op::none(),
    ));
    assert!(text.contains("Restore"), "{text}");
    let text = message(target_review::review(
        &world.library,
        &TargetRequest {
            name: target.name.clone(),
            game_root: world.game.to_string_lossy().into_owned(),
            identifier: world.id.clone(),
            ..Default::default()
        },
        &Op::none(),
    ));
    assert!(text.contains("Restore"), "{text}");
}

#[test]
fn foreign_or_unsafe_receipt_is_read_only_refused() {
    for fault in ["foreign-game", "foreign-target", "unsafe-component"] {
        let (world, _) = prepared([1, 10, 163, 0]);
        let target = apply(&world, &review(&world)).unwrap();
        let path = roots::base(&world.library, &world.id)
            .unwrap()
            .join(target.f4se["root_setup"].as_str().unwrap())
            .join("receipt.json");
        let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        match fault {
            "foreign-game" => {
                let other = world.root().join("another game").to_string_lossy().into_owned();
                record["game"] = other.clone().into();
                record["before"]["game_root"] = other.into();
            }
            "foreign-target" => record["after"]["id"] = "a".repeat(32).into(),
            _ => {
                let entry = record["files"].as_object_mut().unwrap().remove("f4se_loader.exe").unwrap();
                record["files"]["../outside.dll"] = entry;
            }
        }
        std::fs::write(&path, record.to_string()).unwrap();
        let before = files(&world.game);
        let text = message(roots::review_restore(&world.library, &world.id, "", IDLE, &Op::none()));
        assert!(text.contains("Invalid/foreign"), "{fault}: {text}");
        assert_eq!(files(&world.game), before);
    }
}

#[test]
fn same_folder_second_target_cannot_overlap_root_ownership() {
    let (world, archive) = prepared([1, 10, 163, 0]);
    let second = add_target(&world.library, "Second name", &world.game);
    f4se_setup::prepare(
        &world.library,
        &second,
        &f4se_setup::Acquire {
            archive: Some(&archive),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap();
    apply(&world, &review(&world)).unwrap();
    let before = files(&world.game);
    let text = message(roots::review(&world.library, &second, IDLE, &Op::none()));
    assert!(text.contains("Another target"), "{text}");
    assert_eq!(files(&world.game), before);
}

#[test]
fn root_preimage_limit_and_link_refusal_are_read_only() {
    let (world, _) = prepared([1, 10, 163, 0]);
    let oversized = world.game.join("f4se_loader.exe");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(roots::MAX_FILE + 1)
        .unwrap();
    assert!(message(roots::review(&world.library, &world.id, IDLE, &Op::none())).contains("16 MiB"));
    std::fs::remove_file(&oversized).unwrap();
    let moved = world.root().join("linked target");
    std::fs::rename(&world.game, &moved).unwrap();
    junction(&world.game, &moved);
    let text = message(roots::review(&world.library, &world.id, IDLE, &Op::none()));
    assert!(text.contains("reparse") || text.contains("Links"), "{text}");
    assert!(!moved.join(roots::LOCK).exists());
    std::fs::remove_dir(&world.game).unwrap();
}

#[test]
fn partial_root_copy_is_preserved_then_explicitly_reviewed_for_recovery() {
    for stale in [false, true] {
        let (world, _) = prepared([1, 10, 163, 0]);
        let original = files(&world.game);
        let game = world.game.clone();
        let history_folder = roots::base(&world.library, &world.id).unwrap();
        let partial = At(move |name: &str| {
            if name == "f4se_root_setup.before-copy" {
                let operation = std::fs::read_dir(&history_folder)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                let temporary = game.join(format!(
                    ".modbox21-f4se-{}-f4se_loader.exe.tmp",
                    operation.to_string_lossy()
                ));
                std::fs::write(temporary, b"generated partial disk write").unwrap();
            }
        });
        let cancel = CancelToken::new();
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint: &partial,
        };
        let plan = review(&world);
        let text = message(roots::apply(&world.library, &plan, true, IDLE, &op));
        assert!(text.contains("guarded rollback"), "{text}");
        assert!(lock(&world).exists());
        let plan = review_restore(&world);
        assert_eq!(plan.temporaries.len(), 1);
        if stale {
            std::fs::write(world.game.join(&plan.temporaries[0].0), b"another change after review").unwrap();
            let before = files(&world.game);
            let text = message(restore(&world.library, &plan));
            assert!(text.contains("changed after review"), "{text}");
            assert_eq!(files(&world.game), before);
        } else {
            restore(&world.library, &plan).unwrap();
            assert_eq!(files(&world.game), original);
        }
    }
}

#[test]
fn one_imported_modlist_two_root_setups_keep_payloads_and_other_target_separate() {
    let (world, _) = prepared([1, 10, 163, 0]);
    let source = common::make_mo2(world.root());
    world
        .library
        .import_mo2(
            &inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap(),
            None,
            false,
            &Op::none(),
        )
        .unwrap();
    let profile = world
        .library
        .profiles()
        .unwrap()
        .into_iter()
        .find(|item| !world.library.rows(&item.id).unwrap().is_empty())
        .unwrap()
        .id;
    let common_rows = world.library.rows(&profile).unwrap();
    let source_before = files(&source);
    let second_game = make_game(world.root(), "second installation", [1, 10, 984, 0]);
    let second = add_target(&world.library, "New generation", &second_game);
    let cache = world.root().join("second cache");
    std::fs::create_dir_all(&cache).unwrap();
    let archive = package(&cache, [1, 10, 984, 0], &Package::default());
    f4se_setup::prepare(
        &world.library,
        &second,
        &f4se_setup::Acquire {
            archive: Some(&archive),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap();
    let first_target = apply(&world, &review(&world)).unwrap();
    let plan = roots::review(&world.library, &second, IDLE, &Op::none()).unwrap();
    let other = roots::apply(&world.library, &plan, true, IDLE, &Op::none()).unwrap();
    let other_before = files(&second_game);
    for target in [&first_target, &other] {
        let snapshot = world
            .library
            .db(|db| mod_manager::target_profiles::snapshot(db.conn(), &target.id, &profile, false))
            .unwrap();
        let rows: Vec<&Value> = snapshot[1]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| !row["id"].as_str().unwrap().starts_with("f4se-target-"))
            .collect();
        assert_eq!(rows.len(), common_rows.len());
        let root = world.library.root().join(".launch-targets").join(&target.id);
        f4se_setup::validate_ready(target, &Op::none(), Some(&root)).unwrap();
    }
    restore(&world.library, &review_restore(&world)).unwrap();
    assert_eq!(files(&second_game), other_before);
    assert_eq!(files(&source), source_before);
    assert_eq!(world.library.rows(&profile).unwrap(), common_rows);
    assert!(!world.game.join("f4se_loader.exe").exists());
}
