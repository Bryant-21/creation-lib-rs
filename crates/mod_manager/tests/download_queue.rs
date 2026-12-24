#[path = "cdn_support/mod.rs"]
mod cdn;
#[path = "library_support/mod.rs"]
mod support;

use cdn::{Cdn, link};
use mod_manager::downloads::{self, DownloadQueue};
use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::nexus_transport::NexusResponse;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use std::path::{Path, PathBuf};
use support::{FailAt, create, message};

fn library(dir: &Path) -> Library {
    create(dir)
}

fn paused(dir: &Path, cdn: &Cdn) -> (Library, String) {
    let library = library(dir);
    let queue = DownloadQueue::new(&library);
    let id = queue.enqueue(&link(), &Op::none()).unwrap();
    let cancel = CancelToken::new();
    let progress = |_: Option<f64>, _: &str| cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &progress,
        checkpoint: &NoCheckpoint,
    };
    let error = queue.run(&id, Some(cdn), Some(&link()), &op).unwrap_err();
    assert!(matches!(error, Error::DownloadPaused), "{error}");
    let job = queue.get(&id).unwrap();
    assert_eq!(job.state, "paused");
    assert!(library.downloads().unwrap().is_empty());
    (library, id)
}

fn run(queue: &DownloadQueue, id: &str, cdn: &Cdn) -> mod_manager::error::Result<PathBuf> {
    queue.run(id, Some(cdn), None, &Op::none())
}

fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(c);
    }
    text
}

#[test]
fn pause_restart_range_resume_repeated_identity_and_no_credentials_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cdn = Cdn::new();
    let (library, id) = paused(dir.path(), &cdn);
    let checkpoint = DownloadQueue::new(&library).get(&id).unwrap().record.bytes;
    assert!(0 < checkpoint && (checkpoint as usize) < cdn.payload.len());
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    let queue = DownloadQueue::new(&reopened);
    assert_eq!(queue.enqueue(&link(), &Op::none()).unwrap(), id);
    let path = run(&queue, &id, &cdn).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), cdn.payload);
    assert_eq!(
        cdn.last_header("range").unwrap(),
        format!("bytes={checkpoint}-")
    );
    assert_eq!(cdn.last_header("if-range").unwrap(), "\"fixture-v1\"");
    assert_eq!(queue.get(&id).unwrap().state, "complete");
    assert_eq!(library.downloads().unwrap().len(), 1);
    let requests = cdn.request_count();
    assert_eq!(run(&queue, &id, &cdn).unwrap(), path);
    assert_eq!(cdn.request_count(), requests);
    let persisted = std::fs::read(library.root().join("library.sqlite3")).unwrap();
    for secret in [&b"fixture-key"[..], b"fixture-private-ticket", b"https://"] {
        assert!(!persisted.windows(secret.len()).any(|w| w == secret));
    }
    queue.remove(&id).unwrap();
    assert!(queue.records().unwrap().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), cdn.payload);
    assert_eq!(library.downloads().unwrap().len(), 1);
    assert_eq!(queue.enqueue(&link(), &Op::none()).unwrap(), id);
    assert_eq!(run(&queue, &id, &cdn).unwrap(), path);
    assert_eq!(cdn.request_count(), requests);
    assert_eq!(library.downloads().unwrap().len(), 1);
}

#[test]
fn nonmatching_or_weak_validator_restarts_without_appending() {
    for weak in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cdn = Cdn::new();
        if weak {
            *cdn.etag.lock().unwrap() = "W/\"fixture-v1\"".into();
        }
        let (library, id) = paused(dir.path(), &cdn);
        cdn.set_mode(if weak { "normal" } else { "restart" });
        let path = run(&DownloadQueue::new(&library), &id, &cdn).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), cdn.payload);
        if weak {
            assert!(cdn.last_header("range").is_none());
        }
    }
}

#[test]
fn invalid_cdn_response_retains_owned_checkpoint_without_registration() {
    for mode in [
        "bad-range",
        "truncated",
        "oversized",
        "empty-range",
        "shorter-total",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cdn = Cdn::new();
        cdn.expected_md5 = false;
        let (library, id) = paused(dir.path(), &cdn);
        cdn.set_mode(mode);
        let queue = DownloadQueue::new(&library);
        let error = run(&queue, &id, &cdn).unwrap_err();
        assert!(matches!(error, Error::DownloadFailed(_)), "{mode}: {error}");
        assert_eq!(queue.get(&id).unwrap().state, "failed", "{mode}");
        assert!(library.downloads().unwrap().is_empty());
        assert!(
            library
                .root()
                .join("downloads/.partials")
                .join(format!("{id}.part"))
                .is_file()
        );
    }
}

#[test]
fn partial_mutation_rejected_and_verified_crash_tail_is_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let cdn = Cdn::new();
    let (library, id) = paused(dir.path(), &cdn);
    let queue = DownloadQueue::new(&library);
    let (partial, _) = downloads::download_paths(library.root(), &id).unwrap();
    let mut tail = std::fs::read(&partial).unwrap();
    tail.extend_from_slice(b"uncommitted crash tail");
    std::fs::write(&partial, tail).unwrap();
    let path = run(&queue, &id, &cdn).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), cdn.payload);

    let other = tempfile::tempdir().unwrap();
    let (library, id) = paused(other.path(), &cdn);
    let (partial, _) = downloads::download_paths(library.root(), &id).unwrap();
    let original = std::fs::read(&partial).unwrap();
    let mut changed = b"changed prefix".to_vec();
    changed.extend_from_slice(&original[14..]);
    std::fs::write(&partial, changed).unwrap();
    let error = run(&DownloadQueue::new(&library), &id, &cdn).unwrap_err();
    assert!(
        matches!(&error, Error::DownloadFailed(m) if m.contains("partial data changed")),
        "{error}"
    );
}

#[test]
fn finalizing_rename_interruption_recovers_without_network_or_duplicate_payload() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    let queue = DownloadQueue::new(&library);
    let cdn = Cdn::new();
    let id = queue.enqueue(&link(), &Op::none()).unwrap();
    let cancel = CancelToken::new();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &FailAt("downloads.before-commit"),
    };
    queue.run(&id, Some(&cdn), None, &op).unwrap_err();
    assert_eq!(queue.get(&id).unwrap().state, "finalizing");
    assert!(library.downloads().unwrap().is_empty());
    let requests = cdn.request_count();
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    let reopened_queue = DownloadQueue::new(&reopened);
    let path = reopened_queue.run(&id, None, None, &Op::none()).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), cdn.payload);
    assert_eq!(cdn.request_count(), requests);
    assert_eq!(library.downloads().unwrap().len(), 1);
    assert_eq!(reopened_queue.get(&id).unwrap().state, "complete");
}

#[test]
fn completed_archive_change_does_not_silently_reuse_or_delete_it() {
    let dir = tempfile::tempdir().unwrap();
    let cdn = Cdn::new();
    let (library, id) = paused(dir.path(), &cdn);
    let queue = DownloadQueue::new(&library);
    let path = run(&queue, &id, &cdn).unwrap();
    std::fs::write(&path, b"user changed owned archive").unwrap();
    assert!(message(run(&queue, &id, &cdn)).contains("Completed download changed"));
    assert_eq!(std::fs::read(&path).unwrap(), b"user changed owned archive");
}

#[test]
fn failed_partial_removal_preserves_resumable_metadata() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cdn = Cdn::new();
    let (library, id) = paused(dir.path(), &cdn);
    let queue = DownloadQueue::new(&library);
    let (partial, _) = downloads::download_paths(library.root(), &id).unwrap();
    // FILE_SHARE_READ without FILE_SHARE_DELETE makes the unlink fail.
    let _held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&partial)
        .unwrap();
    queue.remove(&id).unwrap_err();
    assert_eq!(queue.get(&id).unwrap().state, "paused");
    assert!(partial.is_file());
}

#[test]
fn cancel_after_receiving_all_bytes_resumes_finalization_without_an_empty_range() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    let queue = DownloadQueue::new(&library);
    let cdn = Cdn::new();
    let id = queue.enqueue(&link(), &Op::none()).unwrap();
    let cancel = CancelToken::new();
    let progress = |fraction: Option<f64>, _: &str| {
        if fraction == Some(1.0) {
            cancel.cancel();
        }
    };
    let op = Op {
        cancel: &cancel,
        progress: &progress,
        checkpoint: &NoCheckpoint,
    };
    assert!(matches!(
        queue.run(&id, Some(&cdn), None, &op).unwrap_err(),
        Error::DownloadPaused
    ));
    let requests = cdn.request_count();
    assert_eq!(
        std::fs::read(run(&queue, &id, &cdn).unwrap()).unwrap(),
        cdn.payload
    );
    assert_eq!(cdn.request_count(), requests);
}

#[test]
fn http_416_requires_exact_strong_eof_proof_without_md5() {
    for proof in [
        "exact",
        "wrong-total",
        "changed-etag",
        "missing-etag",
        "weak-etag",
        "malformed-range",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let library = library(dir.path());
        let queue = DownloadQueue::new(&library);
        let mut cdn = Cdn::new();
        cdn.expected_md5 = false;
        cdn.set_mode("unknown");
        let total = cdn.payload.len();
        let current = std::sync::Arc::new(std::sync::Mutex::new(proof.to_owned()));
        let shared = current.clone();
        *cdn.ranged.lock().unwrap() = Some(Box::new(move |cdn: &Cdn| {
            let mut range = format!("bytes */{total}");
            let mut etag = Some(cdn.etag.lock().unwrap().clone());
            match shared.lock().unwrap().as_str() {
                "wrong-total" => range = format!("bytes */{}", total - 1),
                "changed-etag" => etag = Some("\"different-file\"".into()),
                "missing-etag" => etag = None,
                "weak-etag" => etag = Some(format!("W/{}", etag.unwrap())),
                "malformed-range" => range = "bytes */-1".into(),
                _ => {}
            }
            let mut headers = vec![("Content-Range", range)];
            if let Some(etag) = etag {
                headers.push(("ETag", etag));
            }
            let headers: Vec<(&str, &str)> =
                headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            NexusResponse::from_bytes(416, &headers, b"generated inert error response")
        }));
        let id = queue.enqueue(&link(), &Op::none()).unwrap();
        let cancel = CancelToken::new();
        let all = format!("Downloading {} bytes", thousands(total));
        let progress = |_: Option<f64>, detail: &str| {
            if detail == all {
                cancel.cancel();
            }
        };
        let op = Op {
            cancel: &cancel,
            progress: &progress,
            checkpoint: &NoCheckpoint,
        };
        assert!(matches!(
            queue.run(&id, Some(&cdn), None, &op).unwrap_err(),
            Error::DownloadPaused
        ));
        let checkpoint = queue.get(&id).unwrap().record;
        assert!(
            checkpoint.bytes == total as u64 && checkpoint.total == 0 && checkpoint.md5.is_empty()
        );
        let (partial, _) = downloads::download_paths(library.root(), &id).unwrap();
        if proof != "exact" {
            let error = run(&queue, &id, &cdn).unwrap_err();
            assert!(
                matches!(&error, Error::DownloadFailed(m) if m.contains("EOF response does not prove")),
                "{proof}: {error}"
            );
            let job = queue.get(&id).unwrap();
            assert!(job.state == "failed" && job.record == checkpoint, "{proof}");
            assert!(library.downloads().unwrap().is_empty());
            assert_eq!(std::fs::read(&partial).unwrap(), cdn.payload);
            *current.lock().unwrap() = "exact".into();
        }
        let target = run(&queue, &id, &cdn).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), cdn.payload, "{proof}");
        assert!(!partial.exists());
        assert_eq!(queue.get(&id).unwrap().state, "complete");
        assert_eq!(library.downloads().unwrap().len(), 1);
    }
}

#[test]
fn job_locks_reject_bad_ids_second_owners_and_a_running_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    for invalid in ["../outside", "not-an-id"] {
        assert!(downloads::job_lock(&library, invalid).is_err(), "{invalid}");
    }
    let first = downloads::job_lock(&library, &"a".repeat(32)).unwrap();
    assert!(message(downloads::job_lock(&library, &"a".repeat(32))).contains("Another transfer"));
    downloads::job_lock(&library, &"b".repeat(32)).unwrap();
    drop(first);
    downloads::job_lock(&library, &"a".repeat(32)).unwrap();

    let session = library.root().join("runtime/sessions/fixture");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("status.json"), r#"{"state":"running"}"#).unwrap();
    assert!(message(downloads::job_lock(&library, &"c".repeat(32))).contains("runtime"));
}

#[test]
fn download_lock_rejects_a_reparse_directory_without_touching_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), b"retained fixture").unwrap();
    let locks = library.root().join("downloads").join(".locks");
    std::fs::create_dir_all(locks.parent().unwrap()).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&locks)
        .arg(&outside)
        .output()
        .unwrap();
    assert!(made.status.success(), "junction fixture");
    let error = message(downloads::job_lock(&library, &"a".repeat(32)));
    assert!(error.contains("reparse"), "{error}");
    let names: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["sentinel"]);
    std::fs::remove_dir(&locks).unwrap();
}
