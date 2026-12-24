//! Launches use fake executables and a spawn seam; no game process is ever started.

mod controller_support;
mod pe_package_support;

use mod_manager::controller::{Controller, JobState, LaunchReview};
use mod_manager::executables::Executable;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use controller_support::*;
use pe_package_support::{World, make_game, world};

fn finish(controller: &mut Controller) {
    settle(controller);
    assert!(controller.state.error.is_empty(), "{}", controller.state.error);
}

/// A controller over the world's library with its standalone profile selected.
fn open(world: &World) -> Controller {
    let mut c = controller(world.root());
    c.library = Some(world.library.clone());
    c.state.profile_id = world.profile.clone();
    c.refresh().unwrap();
    c
}

fn fake_exe(directory: &std::path::Path) -> PathBuf {
    let path = directory.join("harmless fixture.exe");
    std::fs::write(&path, b"fixture image; never executed").unwrap();
    path
}

fn direct(binary: &std::path::Path) -> Executable {
    Executable {
        title: "Tool".into(),
        binary: binary.to_string_lossy().into_owned(),
        arguments: "\"two words\" &".into(),
        mode: "direct".into(),
        ..Executable::default()
    }
}

#[test]
fn direct_launch_is_reviewed_then_started_through_the_spawn_seam() {
    let w = world([1, 10, 163, 0]);
    let mut c = open(&w);
    let binary = fake_exe(w.root());
    let saved = c.save_executable(direct(&binary)).unwrap();
    assert_eq!(message(c.start_launch(false, false, false)), "Review the executable before running it.");

    c.prepare_launch(&saved.id).unwrap();
    finish(&mut c);
    assert_eq!(c.state.status, "Launch ready for review.");
    let Some(LaunchReview::Direct(plan)) = &c.state.reviews.launch_review else {
        panic!("expected a direct launch review");
    };
    assert_eq!(plan.argv, [binary.to_string_lossy().into_owned(), "two words".into(), "&".into()]);

    let started = Arc::new(Mutex::new(Vec::new()));
    let record = started.clone();
    c.spawn = Arc::new(move |command| {
        record.lock().unwrap().push(command.get_program().to_owned());
        std::process::Command::new("cmd").args(["/C", "exit", "0"]).spawn()
    });
    c.start_launch(false, false, false).unwrap();
    finish(&mut c);
    assert_eq!(started.lock().unwrap().as_slice(), [binary.clone().into_os_string()]);
    assert!(c.state.reviews.launch_review.is_none());
    assert_eq!(c.state.status, "Started Tool directly. The selected mod profile is not virtualized.");
}

#[test]
fn a_changed_executable_is_refused_at_start_and_never_spawned() {
    let w = world([1, 10, 163, 0]);
    let mut c = open(&w);
    let binary = fake_exe(w.root());
    let saved = c.save_executable(direct(&binary)).unwrap();
    c.prepare_launch(&saved.id).unwrap();
    finish(&mut c);
    std::fs::write(&binary, b"changed").unwrap();
    let spawned = Arc::new(AtomicUsize::new(0));
    let counter = spawned.clone();
    c.spawn = Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        std::process::Command::new("cmd").args(["/C", "exit", "0"]).spawn()
    });
    c.start_launch(false, false, false).unwrap();
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Failed);
    assert!(c.state.error.contains("changed after review"), "{}", c.state.error);
    assert_eq!(spawned.load(Ordering::SeqCst), 0);
    let reason = c.state.error.clone();
    c.inspect_files(false).unwrap();
    finish(&mut c);
    assert_eq!((c.state.error.as_str(), &c.state.launch_error), ("", &reason), "a later job keeps the launch error");
    c.prepare_launch(&saved.id).unwrap();
    assert!(c.state.launch_error.is_empty(), "the next launch clears it");
    finish(&mut c);
}

#[test]
fn an_unready_target_cannot_fall_back_to_the_game_executable() {
    let w = world([1, 10, 163, 0]);
    let mut c = open(&w);
    c.select_target(&w.id).unwrap();
    let executable = c.state.target_executable.clone().unwrap();
    c.prepare_launch(&executable.id).unwrap();
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Failed);
    assert!(c.state.error.contains("F4SE"), "{}", c.state.error);
    assert!(c.state.reviews.launch_review.is_none());
}

#[test]
fn applying_an_automatic_target_prepares_f4se_from_a_cached_official_archive() {
    let w = world([1, 10, 163, 0]);
    let archive = pe_package_support::package(w.root(), [1, 10, 163, 0], &pe_package_support::Package::default());
    let second = make_game(w.root(), "game1", [1, 10, 163, 0]);
    let mut c = open(&w);
    c.review_target("Cached", second.to_str().unwrap(), "").unwrap();
    finish(&mut c);
    c.apply_target(true, archive.to_str().unwrap(), "").unwrap();
    finish(&mut c);
    let target = c.state.targets.iter().find(|t| t.name == "Cached").unwrap();
    assert_eq!(target.f4se["state"], "ready", "{}", target.f4se);
    assert!(c.state.status.starts_with("Matching F4SE prepared"), "{}", c.state.status);
    assert_eq!(c.state.job_state, JobState::Completed);
}
