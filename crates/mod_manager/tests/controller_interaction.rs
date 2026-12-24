mod common;
mod controller_support;

use mod_manager::controller::{Controller, Drag, ViewOrder, validate_intake};
use mod_manager::executables::Executable;
use mod_manager::op::Op;
use mod_manager::organization;
use mod_manager::target_settings::Target;
use serde_json::json;
use std::sync::Arc;
use controller_support::*;

const ASCENDING: ViewOrder<'static> = ViewOrder { sort_by: "priority", descending: false };

fn ids(controller: &Controller) -> Vec<String> {
    let mut rows = controller.library.as_ref().unwrap().rows(&controller.state.profile_id).unwrap();
    rows.sort_by_key(|r| (r.priority, r.id.clone()));
    rows.into_iter().map(|r| r.id).collect()
}

fn selection(controller: &Controller) -> Vec<String> {
    let external: Vec<_> = controller.state.rows.iter().filter(|r| r.kind == "external").map(|r| r.id.clone()).collect();
    vec![external[0].clone(), external[external.len() - 1].clone()]
}

#[test]
fn selected_block_moves_before_or_after_the_target_and_undo_restores_it() {
    for after in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut m = imported(dir.path(), common::make_mo2(dir.path()));
        let c = &mut m.controller;
        let before = ids(c);
        let selected = selection(c);
        let gesture = c.drag_begin(ASCENDING, &selected, &selected[0]).unwrap();
        assert_eq!(gesture.mod_ids.len(), 2);
        let target = before.iter().rev().find(|id| !gesture.mod_ids.contains(id)).unwrap().clone();
        let plan = c.drag_drop(ASCENDING, &gesture, &target, None, after).unwrap().unwrap();
        plan.apply(&m.library, &c.state.profile_id, &Op::none()).unwrap();
        let remaining: Vec<_> = before.iter().filter(|id| !gesture.mod_ids.contains(id)).cloned().collect();
        let index = remaining.iter().position(|id| *id == target).unwrap() + usize::from(after);
        let expected: Vec<_> = [&remaining[..index], &gesture.mod_ids, &remaining[index..]].concat();
        assert_eq!(ids(c), expected, "after={after}");
        let profile = c.state.profile_id.clone();
        m.library.db(|db| db.transaction(|tx| organization::undo(tx, &profile, &Op::none()))).unwrap();
        assert_eq!(ids(c), before);
    }
}

#[test]
fn stale_or_blocked_drags_change_nothing() {
    for change in ["profile", "cached", "database", "runtime", "busy", "sorted", "descending"] {
        let dir = tempfile::tempdir().unwrap();
        let mut m = imported(dir.path(), common::make_mo2(dir.path()));
        let c = &mut m.controller;
        let selected = selection(c);
        let gesture: Drag = c.drag_begin(ASCENDING, &selected, &selected[0]).unwrap();
        let target = c.state.rows.iter().find(|r| !selected.contains(&r.id)).unwrap().id.clone();
        let mut order = ASCENDING;
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match change {
            "profile" => c.state.profile_id = c.state.profiles[1].id.clone(),
            "cached" => c.state.rows[0].priority += 10,
            "database" => {
                let (profile, last) = (c.state.profile_id.clone(), c.state.rows.len() as i64 - 1);
                m.library.reorder(&profile, &selected[0], last).unwrap();
                c.refresh().unwrap();
            }
            "runtime" => c.state.runtime.runtime_status = json!({"state": "running"}),
            "busy" => {
                let wait_for = release.clone();
                c.submit(
                    "Busy",
                    false,
                    move |_| {
                        while !wait_for.load(std::sync::atomic::Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Ok(())
                    },
                    |_, _| Ok(()),
                )
                .unwrap();
            }
            "sorted" => order = ViewOrder { sort_by: "name", descending: false },
            _ => order = ViewOrder { sort_by: "priority", descending: true },
        }
        let error = message(c.drag_drop(order, &gesture, &target, None, false));
        let expected = match change {
            "runtime" | "busy" => "Wait for the current worker and runtime before dropping mods.",
            "sorted" | "descending" => "Choose ascending Priority before dropping load order.",
            _ => "Profile entries changed during this drag.",
        };
        assert!(error.contains(expected), "{change}: {error}");
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        if change == "busy" {
            settle(c);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    let selected = selection(c);
    let error = message(c.drag_begin(ViewOrder { sort_by: "name", descending: false }, &selected, &selected[0]));
    assert!(error.contains("before dragging load order"), "{error}");
}

#[test]
fn intake_accepts_only_ordinary_local_archives_and_folders() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("unpacked");
    std::fs::create_dir(&folder).unwrap();
    assert_eq!(validate_intake(&folder).unwrap(), folder);
    for suffix in ["zip", "7z", "RAR", "fomod"] {
        let archive = dir.path().join(format!("mod.{suffix}"));
        std::fs::write(&archive, b"generated").unwrap();
        assert_eq!(validate_intake(&archive).unwrap(), archive);
    }
    let text = dir.path().join("notes.txt");
    std::fs::write(&text, b"generated").unwrap();
    assert!(message(validate_intake(&text)).contains("Choose a ZIP, 7z, RAR, FOMOD archive or unpacked mod folder."));
    assert!(message(validate_intake(&dir.path().join("absent.zip"))).contains("ordinary existing local mod archive"));
}

fn target(game_root: &str, binary: &str, managed: bool) -> Target {
    Target {
        id: "target".into(),
        name: "Target".into(),
        game_root: game_root.into(),
        binary: binary.into(),
        working_directory: game_root.into(),
        arguments: String::new(),
        defaults: json!({}),
        f4se: json!({"managed": managed}),
    }
}

fn executable(id: &str, binary: &str, hidden: bool) -> Executable {
    Executable { id: id.into(), title: id.into(), binary: binary.into(), hidden, ..Executable::default() }
}

#[test]
fn a_target_launches_its_own_binary_or_a_game_root_executable() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    std::fs::create_dir_all(&game).unwrap();
    let binary = game.join("Fallout4.exe");
    let other = game.join("Other.exe");
    let outside = dir.path().join("elsewhere").join("Tool.exe");
    for file in [&binary, &other, &outside] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"generated").unwrap();
    }
    let mut c = controller(dir.path());
    c.state.targets = vec![target(game.to_str().unwrap(), binary.to_str().unwrap(), false)];
    c.state.target_id = "target".into();
    let fallback = executable("fallback", binary.to_str().unwrap(), false);
    c.state.target_executable = Some(fallback.clone());
    let same = executable("same", binary.to_str().unwrap(), false);
    let root = executable("root", other.to_str().unwrap(), false);
    let far = executable("far", outside.to_str().unwrap(), false);
    c.state.executables = vec![same.clone(), root.clone(), far];
    assert_eq!(c.selected_executable("same").unwrap().1, Some(same));
    assert_eq!(c.selected_executable("root").unwrap().1, Some(root));
    assert_eq!(c.selected_executable("far").unwrap(), ("far".into(), Some(fallback.clone())));
    // A managed target never accepts a different game-root executable.
    c.state.targets[0] = target(game.to_str().unwrap(), binary.to_str().unwrap(), true);
    assert_eq!(c.selected_executable("root").unwrap().1, Some(fallback));
}
