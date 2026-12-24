#[path = "library_support/mod.rs"]
mod support;
#[path = "nexus_support/mod.rs"]
mod nexus_support;

use mod_manager::download_scheduler::{Identity, Scheduler, Selector, Transfer};
use mod_manager::downloads::DownloadQueue;
use mod_manager::library::Library;
use mod_manager::nexus::{NexusClient, NxmLink, parse_nxm};
use mod_manager::nexus_transport::NexusResponse;
use mod_manager::op::Op;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use support::{create, message};
use nexus_support::Fake;

/// Every wait below returns the moment its condition holds, so a generous limit costs nothing
/// when healthy. Starting a stream means a SQLite enqueue and a debug-build hash, which a loaded
/// machine (a full test run beside other builds) stretches well past a few seconds.
const PATIENCE: Duration = Duration::from_secs(60);

fn link(index: usize) -> NxmLink {
    parse_nxm(&format!(
        "nxm://fallout4/mods/123/files/{}?key=private-fixture-link&expires=4000000000&user_id=42",
        index + 1
    ))
    .unwrap()
}

/// A latch the CDN streams wait on, plus a per-stream "entered" signal.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn set(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let guard = self.open.lock().unwrap();
        *self
            .changed
            .wait_timeout_while(guard, timeout, |open| !*open)
            .unwrap()
            .0
    }
}

struct Wire {
    payload: Vec<u8>,
    release: Gate,
    entered: Vec<Gate>,
    active: AtomicUsize,
    maximum: AtomicUsize,
    calls: AtomicUsize,
    fail: bool,
    rate: bool,
}

impl Wire {
    fn new(fail: bool, rate: bool) -> Arc<Self> {
        Arc::new(Self {
            payload: b"generated parallel payload".repeat(100_000),
            release: Gate::default(),
            entered: (0..10).map(|_| Gate::default()).collect(),
            active: AtomicUsize::new(0),
            maximum: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            fail,
            rate,
        })
    }

    fn entered(&self, index: usize) -> bool {
        self.entered[index].wait(PATIENCE)
    }

    fn fake(self: &Arc<Self>) -> Fake {
        let wire = self.clone();
        Fake::new(move |request| {
            let url = url::Url::parse(&request.url).unwrap();
            if url.host_str() == Some("files.nexusmods.com") {
                assert!(request.header("apikey").is_none());
                let index = wire.calls.fetch_add(1, Ordering::SeqCst);
                return Ok(NexusResponse::new(
                    200,
                    &[
                        ("Content-Length", &wire.payload.len().to_string()),
                        ("ETag", "\"parallel-v1\""),
                    ],
                    Stream {
                        wire: wire.clone(),
                        index,
                        body: Cursor::new(wire.payload.clone()),
                        started: false,
                    },
                ));
            }
            let path = url.path().to_owned();
            if wire.rate && path.contains("/files/") {
                return Ok(NexusResponse::from_bytes(
                    429,
                    &[("Retry-After", "60")],
                    b"",
                ));
            }
            nexus_support::json_response(&if path.ends_with("users/validate.json") {
                serde_json::json!({"user_id": 42, "name": "Fixture account", "is_premium": true})
            } else if path.ends_with("download_link.json") {
                serde_json::json!([{"URI": "https://files.nexusmods.com/fixture.zip?ticket=private-fixture-ticket"}])
            } else {
                serde_json::json!({"file_name": "Fixture.zip", "version": "1.2", "md5": nexus_support::md5_hex(&wire.payload)})
            })
        })
    }

    fn client(self: &Arc<Self>) -> NexusClient {
        let mut client = self.fake().client("private-fixture-api-key");
        client.connect().unwrap();
        client
    }
}

struct Stream {
    wire: Arc<Wire>,
    index: usize,
    body: Cursor<Vec<u8>>,
    started: bool,
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if !self.started {
            self.started = true;
            let active = self.wire.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.wire.maximum.fetch_max(active, Ordering::SeqCst);
            self.wire.entered[self.index].set();
            assert!(self.wire.release.wait(PATIENCE));
            if self.wire.fail && self.index == 0 {
                return Err(std::io::Error::other(
                    "generated CDN failure containing private-fixture-ticket",
                ));
            }
        }
        self.body.read(buffer)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.started {
            self.wire.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_transfers(
    scheduler: &Scheduler,
    transfers: &[Arc<Transfer>],
) -> Vec<mod_manager::download_scheduler::Outcome> {
    for transfer in transfers {
        assert!(
            transfer.wait(PATIENCE),
            "transfer did not finish"
        );
    }
    scheduler.poll()
}

#[test]
fn slots_overlap_independent_streams_and_keep_queued_identities_persistent() {
    for slots in [2usize, 3, 4] {
        let dir = tempfile::tempdir().unwrap();
        let library = create(dir.path());
        let wire = Wire::new(false, false);
        let client = wire.client();
        let scheduler = Scheduler::new(library.clone(), slots, None).unwrap();
        let transfers: Vec<_> = (0..=slots)
            .map(|i| scheduler.add(Some(&client), Some(&link(i)), "").unwrap())
            .collect();
        assert!((0..slots).all(|i| wire.entered(i)));
        let queue = DownloadQueue::new(&library);
        wait_until("queued identities", || {
            queue.records().unwrap().len() == slots + 1
        });
        assert_eq!(wire.maximum.load(Ordering::SeqCst), slots);
        assert!(!transfers[slots].is_done());
        assert!(message(scheduler.add(Some(&client), Some(&link(0)), "")).contains("already has"));
        let first = transfers[0].identifier();
        let error = queue
            .run(&first, Some(&client), Some(&link(0)), &Op::none())
            .unwrap_err();
        assert!(error.to_string().contains("Another transfer"), "{error}");
        assert!(message(queue.remove(&first)).contains("Another transfer"));
        // Downloads do not hold the payload transaction lock during network I/O.
        let lease = library.lock(false).unwrap();
        let profile = library
            .create_profile("While downloading", "", "", &Op::none())
            .unwrap();
        drop(lease);
        assert_eq!(library.profiles().unwrap()[0].id, profile.id);
        wire.release.set();
        let outcomes = wait_transfers(&scheduler, &transfers);
        assert_eq!(outcomes.len(), slots + 1);
        assert!(outcomes.iter().all(|o| o.state == "complete"), "{outcomes:?}");
        for outcome in &outcomes {
            assert_eq!(std::fs::read(&outcome.detail).unwrap(), wire.payload);
        }
        assert_eq!(client.api_key(), "private-fixture-api-key");
        let persisted = serde_json::to_string(&queue.records().unwrap()).unwrap();
        assert!(!persisted.contains("private-fixture") && !persisted.contains("nexusmods.com"));
        wire.release.set();
        scheduler.close();
    }
}

#[test]
fn one_paused_transfer_does_not_pause_the_other_stream_and_resumes_locally() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let wire = Wire::new(false, false);
    let client = wire.client();
    let scheduler = Scheduler::new(library.clone(), 2, None).unwrap();
    let first = scheduler.add(Some(&client), Some(&link(0)), "").unwrap();
    let second = scheduler.add(Some(&client), Some(&link(1)), "").unwrap();
    assert!(wire.entered(0) && wire.entered(1));
    scheduler.pause(&Selector::Identity(&first.identity));
    wire.release.set();
    let outcomes = wait_transfers(&scheduler, &[first.clone(), second.clone()]);
    let state = |identity: &Identity| {
        outcomes
            .iter()
            .find(|o| &o.identity == identity)
            .unwrap()
            .state
    };
    assert_eq!(state(&first.identity), "paused");
    assert_eq!(state(&second.identity), "complete");
    let queue = DownloadQueue::new(&library);
    let job = queue.get(&first.identifier()).unwrap();
    assert!(job.state == "paused" && job.record.bytes > 0);
    let resumed = scheduler
        .add(Some(&client), Some(&link(0)), &first.identifier())
        .unwrap();
    let outcomes = wait_transfers(&scheduler, &[resumed]);
    assert_eq!(outcomes[0].state, "complete");
    assert_eq!(library.downloads().unwrap().len(), 2);
    scheduler.close();
}

#[test]
fn failed_stream_is_independent_and_failure_messages_redact_transport_details() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let wire = Wire::new(true, false);
    let client = wire.client();
    let scheduler = Scheduler::new(library.clone(), 2, None).unwrap();
    let transfers = [
        scheduler.add(Some(&client), Some(&link(0)), "").unwrap(),
        scheduler.add(Some(&client), Some(&link(1)), "").unwrap(),
    ];
    assert!(wire.entered(0) && wire.entered(1));
    wire.release.set();
    let outcomes = wait_transfers(&scheduler, &transfers);
    let mut states: Vec<_> = outcomes.iter().map(|o| o.state).collect();
    states.sort();
    assert_eq!(states, ["complete", "failed"]);
    assert!(
        outcomes
            .iter()
            .all(|o| !o.detail.contains("private-fixture"))
    );
    let mut jobs: Vec<_> = DownloadQueue::new(&library)
        .records()
        .unwrap()
        .into_iter()
        .map(|j| j.state)
        .collect();
    jobs.sort();
    assert_eq!(jobs, ["complete", "failed"]);
    scheduler.close();
}

#[test]
fn rate_limit_blocks_other_metadata_requests_and_retains_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let wire = Wire::new(false, true);
    let fake = wire.fake();
    let mut client = fake.client("private-fixture-api-key");
    client.connect().unwrap();
    let scheduler = Scheduler::new(library.clone(), 2, None).unwrap();
    let transfers = [
        scheduler.add(Some(&client), Some(&link(0)), "").unwrap(),
        scheduler.add(Some(&client), Some(&link(1)), "").unwrap(),
    ];
    let outcomes = wait_transfers(&scheduler, &transfers);
    assert!(outcomes.iter().all(|o| o.state == "failed"), "{outcomes:?}");
    let metadata = fake
        .paths()
        .iter()
        .filter(|p| p.contains("/files/"))
        .count();
    assert_eq!(metadata, 1);
    assert_eq!(DownloadQueue::new(&library).records().unwrap().len(), 2);
    assert!(library.downloads().unwrap().is_empty());
    scheduler.close();
}

#[test]
fn close_checkpoints_running_and_waiting_files_for_restart() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let wire = Wire::new(false, false);
    let client = wire.client();
    let scheduler = Scheduler::new(library.clone(), 2, None).unwrap();
    let transfers: Vec<_> = (0..5)
        .map(|i| scheduler.add(Some(&client), Some(&link(i)), "").unwrap())
        .collect();
    assert!(wire.entered(0) && wire.entered(1));
    wait_until("queued identities", || {
        DownloadQueue::new(&library).records().unwrap().len() == 5
    });
    scheduler.pause(&Selector::All);
    wire.release.set();
    scheduler.close();
    assert!(transfers.iter().all(|t| t.is_done()));
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    let jobs = DownloadQueue::new(&reopened).records().unwrap();
    assert!(jobs.len() == 5 && jobs.iter().all(|j| j.state == "paused"), "{jobs:?}");
    assert_eq!(wire.calls.load(Ordering::SeqCst), 2);
    assert!(reopened.downloads().unwrap().is_empty());
    let resume = Scheduler::new(reopened.clone(), 2, None).unwrap();
    let resumed = resume
        .add(Some(&client), Some(&link(4)), &transfers[4].identifier())
        .unwrap();
    assert_eq!(wait_transfers(&resume, &[resumed])[0].state, "complete");
    resume.close();
}

#[test]
fn concurrent_files_keep_distinct_payload_metadata_and_hashes() {
    let payloads: Vec<Vec<u8>> = vec![
        b"first generated file".repeat(90_000),
        b"second generated file".repeat(90_000),
    ];
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let served = payloads.clone();
    let fake = Fake::new(move |request| {
        let url = url::Url::parse(&request.url).unwrap();
        let path = url.path().to_owned();
        if url.host_str() == Some("files.nexusmods.com") {
            let id: usize = path
                .trim_start_matches("/File")
                .trim_end_matches(".zip")
                .parse()
                .unwrap();
            struct Waiting(Arc<std::sync::Barrier>, Cursor<Vec<u8>>, bool);
            impl Read for Waiting {
                fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                    if !self.2 {
                        self.2 = true;
                        self.0.wait();
                    }
                    self.1.read(buffer)
                }
            }
            let data = served[id - 1].clone();
            return Ok(NexusResponse::new(
                200,
                &[("Content-Length", &data.len().to_string())],
                Waiting(barrier.clone(), Cursor::new(data), false),
            ));
        }
        if path.ends_with("users/validate.json") {
            return nexus_support::json_response(
                &serde_json::json!({"user_id": 42, "name": "Fixture", "is_premium": true}),
            );
        }
        let id: usize = path
            .split("/files/")
            .nth(1)
            .unwrap()
            .split(['/', '.'])
            .next()
            .unwrap()
            .parse()
            .unwrap();
        nexus_support::json_response(&if path.ends_with("download_link.json") {
            serde_json::json!([{"URI": format!("https://files.nexusmods.com/File{id}.zip")}])
        } else {
            serde_json::json!({"file_name": format!("File{id}.zip"), "version": id.to_string(), "md5": nexus_support::md5_hex(&served[id - 1])})
        })
    });
    let mut client = fake.client("fixture-key");
    client.connect().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let scheduler = Scheduler::new(library.clone(), 2, None).unwrap();
    let transfers = [
        scheduler.add(Some(&client), Some(&link(0)), "").unwrap(),
        scheduler.add(Some(&client), Some(&link(1)), "").unwrap(),
    ];
    assert!(
        wait_transfers(&scheduler, &transfers)
            .iter()
            .all(|o| o.state == "complete")
    );
    for row in library.downloads().unwrap() {
        let payload = &payloads[row.file_id as usize - 1];
        assert_eq!(&std::fs::read(&row.path).unwrap(), payload);
        assert_eq!(row.checksum, format!("{:x}", Sha256::digest(payload)));
        assert_eq!(row.version, row.file_id.to_string());
    }
    scheduler.close();
}
