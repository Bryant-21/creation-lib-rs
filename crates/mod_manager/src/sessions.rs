use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::process_identity::{ProcessState, session_liveness};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const RECORD_LIMIT: u64 = 65536;
const LIVE_STATES: [&str; 5] = [
    "starting",
    "mapping",
    "running",
    "supervision-failed",
    "identity-unverified",
];

fn json_record(path: &Path) -> Result<Value> {
    reject_links(path)?;
    let file = File::open(path)?;
    if file.metadata()?.len() > RECORD_LIMIT {
        return Err(Error::invalid(
            "Runtime status or active-session pointer exceeds its safety limit.",
        ));
    }
    let mut contents = Vec::new();
    file.take(RECORD_LIMIT + 1).read_to_end(&mut contents)?;
    if contents.len() as u64 > RECORD_LIMIT {
        return Err(Error::invalid("Runtime status exceeds its safety limit."));
    }
    let record: Value = serde_json::from_slice(&contents)
        .map_err(|_| Error::invalid("Invalid runtime session record."))?;
    if !record.is_object() {
        return Err(Error::invalid("Runtime session record must be an object."));
    }
    Ok(record)
}

fn session_candidates(root: &Path, targets: bool, result: &mut BTreeSet<PathBuf>) -> Result<()> {
    reject_links(root)?;
    let profiles = root.join("runtime/profiles");
    reject_links(&profiles)?;
    if profiles.is_dir() {
        for profile in std::fs::read_dir(profiles)? {
            let pointer = profile?.path().join("active.json");
            reject_links(&pointer)?;
            if !pointer.is_file() {
                continue;
            }
            let record = json_record(&pointer)?;
            let name = record
                .get("session")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("Invalid runtime session identity."))?;
            let name = relative_path(name, false)?;
            if name.contains('/') {
                return Err(Error::invalid("Invalid runtime session identity."));
            }
            result.insert(root.join("runtime/sessions").join(name));
        }
    }
    let sessions = root.join("runtime/sessions");
    reject_links(&sessions)?;
    if sessions.is_dir() {
        for session in std::fs::read_dir(sessions)? {
            let path = session?.path();
            reject_links(&path)?;
            if path.is_dir()
                && (path.join("status.json").is_file() || path.join("owner.json").is_file())
            {
                result.insert(path);
            }
        }
    }
    let target_root = root.join(".launch-targets");
    reject_links(&target_root)?;
    if target_root.exists() {
        if !targets {
            return Err(Error::invalid("Nested launch target state is invalid."));
        }
        for (index, target) in std::fs::read_dir(target_root)?.enumerate() {
            if index >= 288 {
                return Err(Error::invalid(
                    "Runtime target state exceeds its 32-active/256-retained target limit.",
                ));
            }
            let path = target?.path();
            reject_links(&path)?;
            if !path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
            if name.len() != 32 || !name.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(Error::invalid("Invalid owned transaction identifier."));
            }
            session_candidates(&path, false, result)?;
        }
    }
    Ok(())
}

/// Every session directory (library root and launch targets) whose recorded state is not final,
/// with its status record (owner fields merged in while still `starting`).
pub fn session_records(root: &Path) -> Result<Vec<(PathBuf, Value)>> {
    let mut candidates = BTreeSet::new();
    session_candidates(root, true, &mut candidates)?;
    let mut result = Vec::new();
    for path in candidates {
        let status = session_record(&path)?;
        if status["state"].as_str().is_some_and(|v| LIVE_STATES.contains(&v)) {
            result.push((path, status));
        }
    }
    Ok(result)
}

fn session_record(path: &Path) -> Result<Value> {
    reject_links(path)?;
    let status_path = path.join("status.json");
    let mut status = if status_path.is_file() {
        json_record(&status_path)?
    } else {
        json!({"state": "starting"})
    };
    if status["state"] == "starting" && path.join("owner.json").is_file() {
        let owner = json_record(&path.join("owner.json"))?;
        if let (Some(status), Some(owner)) = (status.as_object_mut(), owner.as_object()) {
            status.extend(owner.clone());
        }
    }
    Ok(status)
}

pub fn session_path(root: &Path, identifier: &str) -> Result<PathBuf> {
    let name = relative_path(identifier, false)?;
    if name.contains('/') {
        return Err(Error::invalid("Session must be a session identifier."));
    }
    let mut candidates = BTreeSet::new();
    session_candidates(root, true, &mut candidates)?;
    let mut matches = candidates
        .into_iter()
        .filter(|p| p.file_name().and_then(|v| v.to_str()) == Some(&name));
    match (matches.next(), matches.next()) {
        (Some(path), None) => Ok(path),
        _ => Err(Error::invalid(
            "Session was not found or its identity is ambiguous.",
        )),
    }
}

/// Gives a session whose recorded processes are all gone a final state on disk, so a later
/// reuse of its PIDs can never make it look live again.
fn finalize(session: &Path, mut status: Value) -> Result<()> {
    // The helper may have written its real last report after `status` was read and before it
    // was found dead; only the record that was proven dead is replaced.
    if session_record(session)? != status {
        return Ok(());
    }
    // The helper's own failure verdict survives; every other live state ended without one.
    let failed = status["state"] == "supervision-failed";
    status["state"] = json!(if failed { "failed" } else { "interrupted" });
    // Per-process name: several managers may finalize the same session at once.
    let temporary = session.join(format!("status.{}.tmp", std::process::id()));
    reject_links(&temporary)?;
    std::fs::write(&temporary, status.to_string())?;
    std::fs::rename(&temporary, session.join("status.json")).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })?;
    Ok(())
}

/// Sessions whose processes are still (or cannot be proven not) running. An unverifiable
/// creation identity keeps the library locked and is surfaced as `identity-unverified`.
/// A session found ended (helper killed or crashed before its last report) is finalized on disk.
pub fn active_sessions(root: &Path) -> Result<Vec<(PathBuf, Value)>> {
    let mut result = Vec::new();
    for (path, mut status) in session_records(root)? {
        let liveness = session_liveness(&status);
        if liveness == ProcessState::Exited {
            // Best effort: the session is over either way and the next call tries again.
            let _ = finalize(&path, status);
            continue;
        }
        if liveness == ProcessState::Unverified {
            status["state"] = json!("identity-unverified");
            status["error"] = json!(
                "Runtime creation identity cannot be verified; library changes remain locked. No process will be terminated by PID."
            );
        }
        result.push((path, status));
    }
    Ok(result)
}

/// Finished sessions a library keeps; older ones go when a new session starts.
pub const KEPT_SESSIONS: usize = 10;
const FINAL_STATES: [&str; 4] = ["completed", "failed", "interrupted", "cancelled"];

/// `(end time, folder, status)` of the finished sessions in `root/runtime/sessions`, newest first.
/// A session without a final status (live, starting or unreadable) is left out.
fn finished_records(root: &Path) -> Result<Vec<(SystemTime, PathBuf, Value)>> {
    let sessions = root.join("runtime/sessions");
    reject_links(&sessions)?;
    let mut finished = Vec::new();
    if !sessions.is_dir() {
        return Ok(finished);
    }
    for entry in std::fs::read_dir(&sessions)? {
        let path = entry?.path();
        reject_links(&path)?;
        let status = path.join("status.json");
        if !path.is_dir() || !status.is_file() {
            continue;
        }
        let Ok(record) = json_record(&status) else { continue };
        if record["state"].as_str().is_some_and(|state| FINAL_STATES.contains(&state)) {
            finished.push((status.metadata()?.modified()?, path, record));
        }
    }
    finished.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(finished)
}

fn remove_all(paths: impl Iterator<Item = PathBuf>) -> Result<()> {
    // One locked session must not keep the others; the first failure is reported after the rest.
    let mut result = Ok(());
    for path in paths {
        if let Err(error) = std::fs::remove_dir_all(&path) {
            result = Err(error.into());
        }
    }
    result
}

/// Deletes all but the `keep` newest finished sessions.
pub fn prune_finished(root: &Path, keep: usize) -> Result<()> {
    remove_all(finished_records(root)?.into_iter().skip(keep).map(|v| v.1))
}

#[derive(Debug, Clone, PartialEq)]
pub struct FinishedSession {
    pub id: String,
    pub ended: SystemTime,
    pub state: String,
    pub error: String,
    pub bytes: u64,
    /// Holds saves made with isolated documents, which exist nowhere else.
    pub saves: bool,
}

pub fn finished(root: &Path) -> Result<Vec<FinishedSession>> {
    let mut result = Vec::new();
    for (ended, path, status) in finished_records(root)? {
        let (mut bytes, mut saves) = (0, false);
        let mut tree = crate::fs::FileTree::new(&path)?;
        while let Some(entry) = tree.next_entry() {
            let (name, _, info) = entry?;
            bytes += info.len();
            saves |= name.starts_with("output/saves/");
        }
        result.push(FinishedSession {
            id: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            ended,
            state: status["state"].as_str().unwrap_or("").into(),
            error: status["error"].as_str().unwrap_or("").into(),
            bytes,
            saves,
        });
    }
    Ok(result)
}

/// Deletes the finished sessions named by `ids`, except those holding saves.
pub fn remove_finished(root: &Path, ids: &[String]) -> Result<()> {
    let sessions = root.join("runtime/sessions");
    remove_all(finished(root)?.into_iter().filter(|v| !v.saves && ids.contains(&v.id)).map(|v| sessions.join(v.id)))
}

pub fn steam_running() -> Result<bool> {
    Ok(cfg!(windows) && crate::runtime_windows::runtime_process_names()?.contains("steam.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_written_after_the_probe_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("status.json");
        let probed = json!({"state": "running", "helper_pid": 42});
        std::fs::write(&status, r#"{"state":"completed","exit_code":0}"#).unwrap();
        finalize(dir.path(), probed.clone()).unwrap();
        assert_eq!(json_record(&status).unwrap()["state"], "completed");
        std::fs::write(&status, probed.to_string()).unwrap();
        finalize(dir.path(), probed).unwrap();
        assert_eq!(json_record(&status).unwrap()["state"], "interrupted");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "a temporary file was left behind");
    }

    #[test]
    fn pruning_keeps_the_newest_finished_and_every_unfinished_session() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("runtime/sessions");
        let session = |name: &str, status: Option<&str>| {
            let path = sessions.join(name);
            std::fs::create_dir_all(path.join("output")).unwrap();
            if let Some(state) = status {
                std::fs::write(path.join("status.json"), json!({"state": state}).to_string()).unwrap();
                // Distinct modification times order the finished sessions.
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        session("old", Some("completed"));
        session("older-failed", Some("cancelled"));
        session("running", Some("running"));
        session("no-status", None);
        session("newer", Some("interrupted"));
        session("newest", Some("completed"));
        prune_finished(dir.path(), 2).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(&sessions).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["newer", "newest", "no-status", "running"]);

        std::fs::create_dir_all(sessions.join("newer/output/saves")).unwrap();
        std::fs::write(sessions.join("newer/output/saves/Save1.fos"), b"isolated save").unwrap();
        let listed = finished(dir.path()).unwrap();
        assert_eq!(listed.iter().map(|v| (v.id.as_str(), v.saves)).collect::<Vec<_>>(), [("newest", false), ("newer", true)]);
        let ids: Vec<_> = left.clone();
        remove_finished(dir.path(), &ids).unwrap();
        assert!(!sessions.join("newest").exists());
        assert!(["newer", "no-status", "running"].iter().all(|name| sessions.join(name).exists()), "saves and unfinished sessions stay");
    }
}
