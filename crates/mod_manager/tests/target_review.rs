mod common;
#[path = "pe_package_support/mod.rs"]
mod support;

use mod_manager::error::Result;
use mod_manager::executable_catalog as catalog;
use mod_manager::executables::Executable;
use mod_manager::f4se_root_setup::{self as roots, Processes};
use mod_manager::f4se_setup::{self, Acquire};
use mod_manager::launch_resolution::resolve;
use mod_manager::library::{Library, ModChange};
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, Checkpoint, NoProgress, Op};
use mod_manager::target_review::{self, TargetRequest};
use mod_manager::target_settings::{self, Target};
use mod_manager::{target_profiles, target_removal, target_sources};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use support::*;

const IDLE: Processes<'static> = &no_processes;

/// Two games with their own default INI and Data; two targets of one library.
struct Pair {
    world: World,
    games: Vec<PathBuf>,
    ids: Vec<String>,
}

fn pair() -> Pair {
    let dir = tempfile::tempdir().unwrap();
    let mut games = Vec::new();
    for (index, build) in [[1, 10, 163, 0], [1, 11, 240, 0]].into_iter().enumerate() {
        let game = make_game(dir.path(), &format!("game{index}"), build);
        std::fs::write(
            game.join("Fallout4_default.ini"),
            format!("[General]\nTarget={index}\n"),
        )
        .unwrap();
        std::fs::write(game.join("Data/Fallout4.esm"), b"inert header").unwrap();
        games.push(game);
    }
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let profile = create_instance(&library, &games[0]);
    let ids = vec![
        add_target(&library, "FO4 0", &games[0]),
        add_target(&library, "FO4 1", &games[1]),
    ];
    let id = ids[0].clone();
    let game = games[0].clone();
    Pair {
        world: World {
            dir,
            library,
            profile,
            game,
            id,
        },
        games,
        ids,
    }
}

fn request(name: &str, game: &Path, identifier: &str) -> TargetRequest {
    TargetRequest {
        name: name.into(),
        game_root: game.to_string_lossy().into_owned(),
        identifier: identifier.into(),
        ..Default::default()
    }
}

fn review(pair: &Pair, name: &str, game: &Path, identifier: &str) -> Result<target_review::TargetReview> {
    target_review::review(&pair.world.library, &request(name, game, identifier), &Op::none())
}

#[test]
fn repeat_review_and_cancel_failure_stale_input_transaction() {
    let pair = pair();
    let library = &pair.world.library;
    let initial = pair.world.targets();
    let repeat = review(&pair, "FO4 0", &pair.games[0], "").unwrap();
    assert_eq!(
        target_review::apply(library, &repeat, &Op::none()).unwrap(),
        pair.ids[0]
    );
    assert_eq!(pair.world.targets(), initial);
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &mod_manager::op::NoCheckpoint,
    };
    assert!(target_review::apply(library, &repeat, &op).unwrap_err().is_cancelled());
    let plan = review(&pair, "Another", &pair.games[0], "").unwrap();
    with_checkpoint(&FailAt("launch_targets"), |op| {
        assert!(target_review::apply(library, &plan, op).is_err());
    });
    assert_eq!(pair.world.targets().len(), 2);
    let ini = pair.games[0].join("Fallout4_default.ini");
    let hook = At(move |name: &str| {
        if name == "launch_targets" {
            std::fs::write(&ini, "[General]\nChanged=1\n").unwrap();
        }
    });
    let text = with_checkpoint(&hook, |op| message(target_review::apply(library, &plan, op)));
    assert!(text.contains("changed after review"), "{text}");
    assert_eq!(pair.world.targets().len(), 2);
}

#[test]
fn pending_f4se_preparation_is_reported_retained_and_never_ready() {
    let pair = pair();
    open_state(&pair.world.library, &pair.ids[0]);
    let pending = pair
        .world
        .library
        .root()
        .join(".launch-targets")
        .join(&pair.ids[0])
        .join("f4se")
        .join(format!("pending-{}", "a".repeat(32)));
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("partial.zip"), b"incomplete ignored").unwrap();
    let (reopened, report) = Library::open(pair.world.library.root(), false).unwrap();
    let found: Vec<String> = report
        .into_iter()
        .filter_map(|entry| match entry {
            mod_manager::library_runtime::RecoveryEntry::Message(text) => Some(text),
            _ => None,
        })
        .collect();
    assert!(found.iter().any(|text| text.contains("interrupted F4SE preparation")), "{found:?}");
    assert_eq!(std::fs::read(pending.join("partial.zip")).unwrap(), b"incomplete ignored");
    let targets = reopened.db(|db| target_settings::targets(db.conn())).unwrap();
    assert_ne!(targets[0].f4se["state"], "ready");
}

/// Creates and marks the target's state folder, as opening a target library does.
fn open_state(library: &Library, id: &str) {
    library
        .db(|db| mod_manager::library_view::TargetState::open(db.conn(), library, id))
        .unwrap();
}

fn sql(library: &Library, statement: &str) {
    library
        .db(|db| {
            db.conn().execute_batch(statement)?;
            Ok(())
        })
        .unwrap();
}

fn removal_context() -> (Pair, PathBuf) {
    let pair = pair();
    let shared = pair.world.root().join("shared mod");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("file.txt"), b"shared").unwrap();
    sql(
        &pair.world.library,
        &format!(
            "INSERT INTO mods(id,name,source,kind,version) VALUES ('mod','Shared mod','{}','external','1');
             INSERT INTO entries VALUES ('{}','mod',0,1,'Logical group');",
            shared.to_string_lossy().replace('\'', "''"),
            pair.world.profile
        ),
    );
    (pair, shared)
}

fn atomically<T>(library: &Library, body: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
    library.db(|db| {
        let result = body(db.conn());
        db.conn()
            .execute_batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
        result
    })
}

fn signature(pair: &Pair, id: &str) -> String {
    pair.world
        .library
        .db(|db| target_profiles::signature(db.conn(), id, &pair.world.profile))
        .unwrap()
}

#[test]
fn removal_restore_preserves_all_owned_and_external_files_and_overlays() {
    let (pair, shared) = removal_context();
    let library = &pair.world.library;
    let id = &pair.ids[0];
    open_state(library, id);
    let owned = library
        .root()
        .join(".launch-targets")
        .join(id)
        .join("runtime/profiles")
        .join(&pair.world.profile)
        .join("saves/inert.fos");
    std::fs::create_dir_all(owned.parent().unwrap()).unwrap();
    std::fs::write(&owned, b"owned save").unwrap();
    let plan = atomically(library, |conn| {
        let plan = target_settings::review_options(conn, library, id, "-v", &Op::none())?;
        target_settings::apply_options(conn, library, &plan, &Op::none())
    });
    plan.unwrap();
    atomically(library, |conn| {
        target_sources::set_enabled(conn, library, id, &pair.world.profile, &["mod".into()], false, &Op::none())
    })
    .unwrap();
    let before = signature(&pair, id);
    let plan = target_removal::review(library, id, false, &Op::none()).unwrap();
    target_removal::apply(library, &plan, &Op::none()).unwrap();
    assert_eq!(pair.world.targets().len(), 1);
    assert_eq!(target_removal::removed(library).unwrap()[0].id, *id);
    assert_eq!(std::fs::read(&owned).unwrap(), b"owned save");
    assert_eq!(std::fs::read(shared.join("file.txt")).unwrap(), b"shared");
    assert!(pair.games.iter().all(|game| game.join("Fallout4.exe").is_file()));
    let plan = target_removal::review(library, id, true, &Op::none()).unwrap();
    target_removal::apply(library, &plan, &Op::none()).unwrap();
    assert_eq!(pair.world.targets().len(), 2);
    assert!(target_removal::removed(library).unwrap().is_empty());
    assert_eq!(signature(&pair, id), before);
}

#[test]
fn a_target_mod_switch_updates_that_targets_plugins_only() {
    let (pair, shared) = removal_context();
    let (library, profile) = (&pair.world.library, &pair.world.profile);
    let (id, other) = (&pair.ids[0], &pair.ids[1]);
    std::fs::write(shared.join("Mine.esp"), b"inert").unwrap();
    let variant = pair.world.root().join("variant");
    std::fs::create_dir_all(&variant).unwrap();
    std::fs::write(variant.join("Variant.esp"), b"inert").unwrap();
    let base = || serde_json::to_value(&library.profiles().unwrap().remove(0).files).unwrap();
    let files = |target: &str| library.db(|db| target_profiles::files(db.conn(), target, profile, &base())).unwrap();
    for target in &pair.ids {
        let mut own = files(target);
        own["plugins.txt"] = json!("*Other.esp\n*Mine.esp\n");
        own["loadorder.txt"] = json!("Other.esp\nMine.esp\n");
        own["_modbox_plugin_validation"] = json!("{}");
        library.db(|db| target_profiles::write_files(db.conn(), target, profile, &own)).unwrap();
    }
    let shared_files = base();
    let switch = |enabled| {
        atomically(library, |c| target_sources::set_enabled(c, library, id, profile, &["mod".into()], enabled, &Op::none())).unwrap()
    };
    let customize = |request: serde_json::Value| {
        let plan = library.db(|db| target_sources::review(db.conn(), library, id, profile, "mod", &request, &Op::none())).unwrap();
        atomically(library, |c| target_sources::apply(c, library, &plan, true, &Op::none())).unwrap()
    };

    switch(false);
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n");
    // Run refuses a list that differs from its saved review, so the outdated review must go.
    assert!(files(id).get("_modbox_plugin_validation").is_none());
    assert_eq!(files(id)["loadorder.txt"], "Other.esp\nMine.esp\n");
    switch(true);
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n*Mine.esp\n");
    // The mod source dialog switches the mod too: off here, then on again by a reset to the shared state.
    customize(json!({"source": "", "version": "", "enabled": false}));
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n");
    customize(json!({"source": "", "version": "", "enabled": null, "reset": true}));
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n*Mine.esp\n");
    // A target with its own copy of the mod loads that copy's plugins.
    switch(false);
    customize(json!({"source": variant, "version": "", "enabled": true}));
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n*Variant.esp\n");
    // A reset of the switches (Sync) keeps that copy.
    library.db(|db| db.immediate(|tx| target_sources::replace_switches(tx, id, profile, &json!({})))).unwrap();
    let kept = library.db(|db| target_sources::sources(db.conn(), id)).unwrap()["mod"].clone();
    assert!(kept["enabled"].is_null() && !kept["source"].as_str().unwrap().is_empty(), "{kept}");

    assert_eq!(files(other)["plugins.txt"], "*Other.esp\n*Mine.esp\n");
    assert_eq!(base(), shared_files);
}

#[test]
fn a_shared_mod_switch_updates_the_targets_that_keep_their_own_plugins() {
    let (pair, shared) = removal_context();
    let (library, profile) = (&pair.world.library, &pair.world.profile);
    let (id, other) = (&pair.ids[0], &pair.ids[1]);
    std::fs::write(shared.join("Mine.esp"), b"inert").unwrap();
    let files = |target: &str| {
        let base = serde_json::to_value(&library.profiles().unwrap().remove(0).files).unwrap();
        library.db(|db| target_profiles::files(db.conn(), target, profile, &base)).unwrap()
    };
    let switch = |enabled| library.customize(profile, "mod", &ModChange { enabled: Some(enabled), ..ModChange::default() }).unwrap();

    // Targets without a plugin list of their own keep following the profile's.
    switch(false);
    switch(true);
    assert_eq!(files(id)["plugins.txt"], "*Mine.esp\n");
    let own: i64 = library.db(|db| Ok(db.conn().query_row("SELECT count(*) FROM launch_target_profiles", [], |r| r.get(0))?)).unwrap();
    assert_eq!(own, 0);

    for target in &pair.ids {
        let mut own = files(target);
        own["plugins.txt"] = json!("*Other.esp\n*Mine.esp\n");
        own["loadorder.txt"] = json!("Other.esp\nMine.esp\n");
        own["_modbox_plugin_validation"] = json!("{}");
        library.db(|db| target_profiles::write_files(db.conn(), target, profile, &own)).unwrap();
    }
    // The other target has its own choice for this mod, so the shared switch does not reach it.
    atomically(library, |c| target_sources::set_enabled(c, library, other, profile, &["mod".into()], true, &Op::none())).unwrap();
    switch(false);
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n");
    assert!(files(id).get("_modbox_plugin_validation").is_none());
    assert_eq!(files(other)["plugins.txt"], "*Other.esp\n*Mine.esp\n");
    assert_eq!(files(other)["_modbox_plugin_validation"], "{}");
    switch(true);
    assert_eq!(files(id)["plugins.txt"], "*Other.esp\n*Mine.esp\n");
}

#[test]
fn removal_rolls_back_at_the_commit_boundary() {
    for outcome in ["cancelled", "failed"] {
        let (pair, _) = removal_context();
        let library = &pair.world.library;
        let id = &pair.ids[0];
        let plan = target_removal::review(library, id, false, &Op::none()).unwrap();
        let before = (pair.world.targets(), library.rows(&pair.world.profile).unwrap(), signature(&pair, id));
        let cancel = CancelToken::new();
        let phase = if outcome == "cancelled" {
            Box::new(CancelAt("target_removal", &cancel)) as Box<dyn Checkpoint>
        } else {
            Box::new(FailAt("target_removal"))
        };
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint: phase.as_ref(),
        };
        assert!(target_removal::apply(library, &plan, &op).is_err(), "{outcome}");
        let after = (pair.world.targets(), library.rows(&pair.world.profile).unwrap(), signature(&pair, id));
        assert_eq!(after, before, "{outcome}");
    }
}

#[test]
fn removal_and_restore_refuse_a_game_root_lock() {
    for restore in [false, true] {
        let (pair, _) = removal_context();
        let library = &pair.world.library;
        if restore {
            let plan = target_removal::review(library, &pair.ids[0], false, &Op::none()).unwrap();
            target_removal::apply(library, &plan, &Op::none()).unwrap();
        }
        let lock = pair.games[0].join(roots::LOCK);
        std::fs::write(&lock, b"foreign ownership").unwrap();
        let text = message(target_removal::review(library, &pair.ids[0], restore, &Op::none()));
        assert!(text.contains("pending game-root"), "{text}");
        assert_eq!(std::fs::read(&lock).unwrap(), b"foreign ownership");
    }
}

fn root_receipt(world: &World) -> PathBuf {
    let folder = std::fs::read_dir(roots::base(&world.library, &world.id).unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    folder.join("receipt.json")
}

#[test]
fn removal_refuses_pending_history_and_history_changed_after_review() {
    let (world, _) = prepared([1, 10, 163, 0]);
    let library = &world.library;
    let plan = roots::review(library, &world.id, IDLE, &Op::none()).unwrap();
    roots::apply(library, &plan, true, IDLE, &Op::none()).unwrap();
    let text = message(target_removal::review(library, &world.id, false, &Op::none()));
    assert!(text.contains("Restore/recover"), "{text}");
    let plan = roots::review_restore(library, &world.id, "", IDLE, &Op::none()).unwrap();
    roots::restore(library, &plan, true, IDLE, &Op::none()).unwrap();
    let plan = target_removal::review(library, &world.id, false, &Op::none()).unwrap();
    let receipt = root_receipt(&world);
    let mut text = std::fs::read_to_string(&receipt).unwrap();
    text.push('\n');
    std::fs::write(&receipt, text).unwrap();
    let text = message(target_removal::apply(library, &plan, &Op::none()));
    assert!(text.contains("history changed after"), "{text}");
    assert_eq!(world.targets().len(), 1);
}

/// A complete installation: game, matching F4SE, scripts and a default INI.
fn installation(root: &Path, build: [u32; 4]) -> PathBuf {
    let game = make_game(root.parent().unwrap(), root.file_name().unwrap().to_str().unwrap(), build);
    std::fs::create_dir_all(game.join("Data/Scripts")).unwrap();
    let release = f4se_setup::release(&build).unwrap();
    let loader: Vec<u32> = release.version.split('.').map(|v| v.parse().unwrap()).collect();
    image(
        &game.join("f4se_loader.exe"),
        "",
        b"",
        Some([loader[0], loader[1], loader[2], 0]),
    );
    image(&game.join(f4se_setup::runtime_name(&build)), "", b"", None);
    if release.steam_loader {
        image(&game.join("f4se_steam_loader.dll"), "", b"", None);
    }
    std::fs::write(game.join("Data/Scripts/F4SE.pex"), b"generated inert script").unwrap();
    std::fs::write(
        game.join("Fallout4_default.ini"),
        format!("[General]\nInstallation={}\n", game.file_name().unwrap().to_string_lossy()),
    )
    .unwrap();
    game
}

fn configured() -> (tempfile::TempDir, Library, Vec<PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let games = vec![
        installation(&dir.path().join("old"), [1, 10, 163, 0]),
        installation(&dir.path().join("selected"), [1, 11, 240, 0]),
    ];
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    create_instance(&library, &games[0]);
    (dir, library, games)
}

fn targets_of(library: &Library) -> Vec<Target> {
    library.db(|db| target_settings::targets(db.conn())).unwrap()
}

#[test]
fn staged_loader_uses_explicit_association_not_parent() {
    let (dir, library, games) = configured();
    let id = add_target(&library, "Managed", &games[0]);
    let archive = package(dir.path(), [1, 10, 163, 0], &Package::default());
    let target = f4se_setup::prepare(
        &library,
        &id,
        &Acquire {
            archive: Some(&archive),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap();
    let mut imported = target.executable();
    imported.id = "copied-definition".into();
    imported.title = "Staged F4SE".into();
    imported.working_directory = String::new();
    let result = resolve(&library, &imported, "", "", &Op::none()).unwrap();
    assert_eq!(result.target_id, id);
    assert_eq!(result.game_root, target.game_root);
    assert_eq!(result.executable.id, target.executable().id);
    assert_eq!(result.executable.working_directory, target.working_directory);
    let orphan = library.root().join("unassociated");
    image(&orphan.join("f4se_loader.exe"), "", b"", None);
    imported.binary = orphan.join("f4se_loader.exe").to_string_lossy().into_owned();
    let text = message(resolve(&library, &imported, "", "", &Op::none()));
    assert!(text.contains("registered target association"), "{text}");
}

#[test]
fn invalid_cancelled_failed_resolution_never_selects_old_data() {
    for fault in ["cancel", "commit", "missing", "x86"] {
        let (_dir, library, games) = configured();
        let executable = Executable {
            id: "fixture".into(),
            title: "F4SE".into(),
            binary: games[1].join("f4se_loader.exe").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let fail = FailAt("launch_targets");
        let checkpoint: &dyn Checkpoint = if fault == "commit" { &fail } else { &mod_manager::op::NoCheckpoint };
        match fault {
            "cancel" => cancel.cancel(),
            "missing" => std::fs::remove_file(games[1].join("Fallout4.exe")).unwrap(),
            "x86" => {
                pe(&games[1].join("Fallout4.exe"), 0x14c);
            }
            _ => {}
        }
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint,
        };
        assert!(resolve(&library, &executable, "", "", &op).is_err(), "{fault}");
        assert!(targets_of(&library).is_empty(), "{fault}");
    }
}

#[test]
fn existing_loader_launch_does_not_require_catalog_version() {
    for version in [None, Some([9, 9, 9, 0])] {
        for build in [[1, 11, 240, 0], [1, 2, 3, 0]] {
            let (_dir, library, games) = configured();
            image(&games[1].join("f4se_loader.exe"), "", b"", version);
            image(&games[1].join("Fallout4.exe"), "", b"", Some(build));
            let before = files(&games[1]);
            let executable = Executable {
                id: "external".into(),
                title: "Custom F4SE".into(),
                binary: games[1].join("f4se_loader.exe").to_string_lossy().into_owned(),
                ..Default::default()
            };
            let resolution = resolve(&library, &executable, "", "", &Op::none()).unwrap();
            assert_eq!(resolution.game_root, games[1].to_string_lossy());
            let target = targets_of(&library).remove(0);
            assert_eq!(target.id, resolution.target_id);
            assert!(!target.managed());
            assert_eq!(resolution.executable.id, target.executable().id);
            let ready = f4se_setup::validate_launch(&target, &Op::none(), None).unwrap();
            assert_eq!(ready["managed"], false);
            assert_eq!(files(&games[1]), before);
        }
    }
}

fn runtime_session(library: &Library) {
    let session = library.root().join("runtime/sessions/generated");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(
        session.join("status.json"),
        json!({"state": "running", "identity_unverified": true}).to_string(),
    )
    .unwrap();
}

#[test]
fn active_session_blocks_association_but_not_an_existing_target() {
    let (_dir, library, games) = configured();
    let executable = Executable {
        id: "fixture".into(),
        title: "F4SE".into(),
        binary: games[1].join("f4se_loader.exe").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let first = resolve(&library, &executable, "", "", &Op::none()).unwrap();
    runtime_session(&library);
    assert!(library.runtime_active().unwrap());
    let second = resolve(&library, &executable, &first.target_id, "", &Op::none()).unwrap();
    assert_eq!(second, first);
    assert_eq!(targets_of(&library).len(), 1);
    let other = Executable {
        binary: games[0].join("f4se_loader.exe").to_string_lossy().into_owned(),
        ..executable
    };
    let text = message(resolve(&library, &other, "", "", &Op::none()));
    assert!(text.contains("runtime"), "{text}");
}

fn tool(path: &Path, machine: u16) -> Executable {
    Executable {
        id: "fo4edit".into(),
        title: "FO4Edit".into(),
        binary: pe(path, machine).to_string_lossy().into_owned(),
        ..Default::default()
    }
}

#[test]
fn a_tool_outside_the_game_uses_the_instance_game_or_the_selected_target() {
    let (dir, library, games) = configured();
    let executable = tool(&dir.path().join("tools/FO4Edit64.exe"), 0x8664);
    let text = message(resolve(&library, &executable, "", "", &Op::none()));
    assert!(text.contains("instance's game folder"), "{text}");
    assert!(targets_of(&library).is_empty());

    let instance = games[1].to_string_lossy();
    let first = resolve(&library, &executable, "", &instance, &Op::none()).unwrap();
    assert_eq!(first.game_root, instance);
    assert_eq!(first.executable, executable);
    let target = targets_of(&library).remove(0);
    assert_eq!(target.id, first.target_id);
    assert_eq!(Path::new(&target.binary).parent().unwrap(), games[1]);
    let again = resolve(&library, &executable, "", &instance, &Op::none()).unwrap();
    assert_eq!(again, first);

    let selected = add_target(&library, "Selected", &games[0]);
    let chosen = resolve(&library, &executable, &selected, &instance, &Op::none()).unwrap();
    assert_eq!(chosen.target_id, selected);
    assert_eq!(chosen.game_root, games[0].to_string_lossy());
    assert_eq!(chosen.executable, executable);
    assert_eq!(targets_of(&library).len(), 2);
}

fn catalog_world() -> (tempfile::TempDir, Library) {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    (dir, library)
}

#[test]
fn catalog_edit_order_default_remove_repeat_import_reopen_source_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let ini = source.join("ModOrganizer.ini");
    let mut text = std::fs::read_to_string(&ini).unwrap();
    text.push_str("\n[customExecutables]\n1\\title=F4SE\n1\\binary=C:/Fixture/f4se_loader.exe\n2\\title=Game\n2\\binary=C:/Fixture/Fallout4.exe\n");
    std::fs::write(&ini, text).unwrap();
    let original = std::fs::read(&ini).unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &Op::none()).unwrap();
    let instance = library.profiles().unwrap()[0].files["_modbox_instance_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let listed = library.executables(&instance).unwrap();
    let (first, second) = (listed[0].clone(), listed[1].clone());
    let added = Executable {
        id: "added".into(),
        title: "Tool".into(),
        binary: "C:/Fixture/Tool.exe".into(),
        mode: "direct".into(),
        instance_id: instance.clone(),
        ..Default::default()
    };
    let edited = Executable {
        title: "My loader".into(),
        arguments: "-v".into(),
        working_directory: "C:/Fixture".into(),
        ..first
    };
    let expected = catalog::snapshot(&library, &instance).unwrap();
    catalog::save(
        &library,
        &instance,
        &expected,
        &[added.clone(), edited.clone()],
        &edited.id,
        &Op::none(),
    )
    .unwrap();
    library.import_mo2(&preview, None, true, &Op::none()).unwrap();
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    let listed = reopened.executables(&instance).unwrap();
    assert_eq!(catalog::ordered(&reopened, listed.clone(), &instance).unwrap(), [added, edited.clone()]);
    assert_eq!(catalog::preferences(&reopened, &instance).unwrap().default, edited.id);
    assert!(!listed.contains(&second));
    assert_eq!(std::fs::read(&ini).unwrap(), original);
}

#[test]
fn catalog_draft_is_atomic_on_failure_cancel_and_staleness() {
    for fault in ["cancel", "commit", "stale", "hidden-default"] {
        let (_dir, library) = catalog_world();
        let old = library
            .save_executable(&Executable {
                id: "original".into(),
                title: "Original".into(),
                binary: "C:/Fixture/Tool.exe".into(),
                ..Default::default()
            })
            .unwrap();
        let expected = catalog::snapshot(&library, "").unwrap();
        let mut changed = Executable {
            title: "Changed".into(),
            ..old.clone()
        };
        let cancel = CancelToken::new();
        let fail = FailAt("executable_catalog");
        let canceller = CancelAt("executable_catalog", &cancel);
        let checkpoint: &dyn Checkpoint = match fault {
            "cancel" => &canceller,
            "commit" => &fail,
            _ => &mod_manager::op::NoCheckpoint,
        };
        if fault == "stale" {
            library
                .save_executable(&Executable {
                    arguments: "new external metadata".into(),
                    ..old.clone()
                })
                .unwrap();
        } else if fault == "hidden-default" {
            changed.hidden = true;
        }
        let before = library.executables("").unwrap();
        let op = Op {
            cancel: &cancel,
            progress: &NoProgress,
            checkpoint,
        };
        let id = changed.id.clone();
        assert!(catalog::save(&library, "", &expected, &[changed], &id, &op).is_err(), "{fault}");
        assert_eq!(library.executables("").unwrap(), before, "{fault}");
        assert_eq!(catalog::preferences(&library, "").unwrap(), catalog::Preferences::default(), "{fault}");
    }
}
