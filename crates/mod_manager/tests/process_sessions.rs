use mod_manager::process_identity::{
    ProcessIdentity, ProcessState, current_process_identity, session_liveness_with,
    unopened_process_state, valid_process_identity,
};
use mod_manager::sessions::{active_sessions, session_path, session_records};
use serde_json::{Value, json};
use std::path::Path;

fn token(pid: u32, created: u64) -> Value {
    json!({"pid": pid, "created": created.to_string()})
}

#[test]
fn invalid_or_legacy_identities_are_not_adopted() {
    for value in [
        json!(null),
        json!({"pid": 42}),
        json!({"pid": true, "created": "123"}),
        json!({"pid": -1, "created": "123"}),
        json!({"pid": 4294967296u64, "created": "123"}),
        json!({"pid": 42, "created": "00123"}),
        json!({"pid": 42, "created": "0"}),
        json!({"pid": 42, "created": "18446744073709551616"}),
        json!({"pid": 42, "created": "\u{661}\u{662}\u{663}"}),
        json!({"pid": 42, "created": "123456789", "extra": "metadata"}),
    ] {
        assert!(!valid_process_identity(&value), "{value}");
    }
    assert!(valid_process_identity(&token(42, 123456789)));
}

#[test]
fn child_identity_completeness_and_query_failure_stay_locked() {
    let exited = |_: &ProcessIdentity| ProcessState::Exited;
    let mut status = json!({"helper_pid": 42, "helper_identity": token(42, 1), "children": [50]});
    assert_eq!(session_liveness_with(&status, exited), ProcessState::Unverified);
    status["child_identities"] = json!([token(50, 1)]);
    assert_eq!(session_liveness_with(&status, exited), ProcessState::Exited);
    assert_eq!(
        session_liveness_with(&status, |i| if i.pid == 50 { ProcessState::Alive } else { ProcessState::Exited }),
        ProcessState::Alive
    );
    status["identity_unverified"] = json!(true);
    assert_eq!(session_liveness_with(&status, exited), ProcessState::Unverified);
}

fn session(path: &Path, state: &str) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join("status.json"), json!({"state": state}).to_string()).unwrap();
}

#[test]
fn registry_finds_targets_and_deduplicates_legacy_pointers() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let first = root.join("runtime/sessions/first");
    let second = root.join(".launch-targets").join("a".repeat(32)).join("runtime/sessions/second");
    session(&first, "running");
    session(&second, "completed");
    let profile = root.join("runtime/profiles/p");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("active.json"), r#"{"session":"first"}"#).unwrap();
    let records = session_records(root).unwrap();
    assert_eq!(records.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![first]);
    assert_eq!(session_path(root, "second").unwrap(), second);
    assert!(session_path(root, "missing").is_err());
    std::fs::write(profile.join("active.json"), r#"{"session":"../escape"}"#).unwrap();
    assert!(session_records(root).is_err());
}

#[test]
fn oversized_status_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("runtime/sessions/oversized");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("status.json"), " ".repeat(65537)).unwrap();
    assert!(session_records(root.path()).is_err());
}

#[cfg(windows)]
#[test]
fn active_sessions_follow_creation_identity() {
    let own = serde_json::to_value(current_process_identity().unwrap()).unwrap();
    let wrong = json!({"pid": own["pid"], "created": (own["created"].as_str().unwrap().parse::<u64>().unwrap() + 1).to_string()});
    let root = tempfile::tempdir().unwrap();
    let write = |name: &str, status: Value| {
        let dir = root.path().join("runtime/sessions").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
    };
    write("alive", json!({"state": "running", "helper_pid": own["pid"], "helper_identity": own}));
    write("reused", json!({"state": "running", "helper_pid": own["pid"], "helper_identity": wrong}));
    write("legacy", json!({"state": "running", "helper_pid": own["pid"]}));
    // PID 4 (System) cannot be opened unelevated and was not created at time 1: a reused PID.
    write("unopenable", json!({"state": "running", "helper_pid": 4, "helper_identity": token(4, 1)}));
    write("unsupervised", json!({"state": "supervision-failed", "error": "kept", "helper_pid": own["pid"], "helper_identity": wrong}));
    let active = active_sessions(root.path()).unwrap();
    let names: Vec<_> = active.iter().map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
    assert_eq!(names, ["alive", "legacy"]);
    assert_eq!(active[0].1["state"], "running");
    assert_eq!(active[1].1["state"], "identity-unverified");
    let recorded = |name: &str| -> Value {
        let path = root.path().join("runtime/sessions").join(name).join("status.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    // Ended sessions get a final state on disk; sessions that may still run are left alone.
    assert_eq!(recorded("reused")["state"], "interrupted");
    assert_eq!(recorded("reused")["helper_identity"], wrong);
    assert_eq!(recorded("unopenable")["state"], "interrupted");
    assert_eq!(recorded("unsupervised")["state"], "failed");
    assert_eq!(recorded("unsupervised")["error"], "kept");
    assert_eq!(recorded("alive")["state"], "running");
    assert_eq!(recorded("legacy")["state"], "running");
    // A final record is never probed again, so the PID's next owner cannot lock the library.
    write("reused", json!({"state": "interrupted", "helper_pid": own["pid"], "helper_identity": own}));
    assert_eq!(active_sessions(root.path()).unwrap().len(), 2);
}

#[test]
fn a_pid_reused_by_an_unopenable_process_ends_the_session() {
    let status = json!({"state": "running", "helper_pid": 42, "helper_identity": token(42, 100),
        "pid": 50, "process_identity": token(50, 200), "children": [50], "child_identities": [token(50, 200)]});
    let liveness = |listed: Option<u64>| {
        session_liveness_with(&status, |identity| match identity.pid {
            50 => unopened_process_state(identity, listed),
            _ => ProcessState::Exited,
        })
    };
    assert_eq!(unopened_process_state(&ProcessIdentity { pid: 50, created: "200".into() }, Some(999)), ProcessState::Reused);
    assert_eq!(liveness(Some(999)), ProcessState::Exited);
    assert_eq!(liveness(None), ProcessState::Exited);
    // Still listed with the recorded creation time: the game itself, so the library stays locked.
    assert_eq!(liveness(Some(200)), ProcessState::Unverified);
}
