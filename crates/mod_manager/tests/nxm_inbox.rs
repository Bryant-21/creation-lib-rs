//! nxm routing and the inbox.
//! Windows are Inbox values (several per process, each on its own uniquely named pipe); one test
//! re-runs this binary as a separate process to prove cross-process routing.

#[path = "cdn_support/mod.rs"]
mod fixture;

use fixture::{LINK, link};
use mod_manager::error::Error;
use mod_manager::nexus::parse_nxm;
use mod_manager::nxm_instances::{
    Context, Destination, Inbox, Reply, Request, discover, forward_link, forward_link_with, send,
    take_startup, validate_reply,
};
use mod_manager::process_identity::{ProcessIdentity, from_handle};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// `forward_link`/`take_startup` share one process-wide pending slot.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn context(root: &Path, name: &str, game: &str) -> Context {
    Context {
        library_id: "fixture".into(),
        library_root: root.to_string_lossy().into_owned(),
        profile_id: "fixture".into(),
        profile_name: name.into(),
        game: game.into(),
        ready: true,
        ..Context::default()
    }
}

fn request() -> Request {
    Request::new(&uuid::Uuid::new_v4().simple().to_string(), link())
}

struct Windows {
    directory: std::path::PathBuf,
    root: std::path::PathBuf,
    _guard: tempfile::TempDir,
}

impl Windows {
    fn new() -> Self {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("library");
        std::fs::create_dir(&root).unwrap();
        Self {
            directory: guard.path().join("ipc"),
            root,
            _guard: guard,
        }
    }

    fn open(&self, name: &str, game: &str) -> Inbox {
        Inbox::new(&self.directory, Some(context(&self.root, name, game))).unwrap()
    }
}

fn pending(inbox: &Inbox) -> Vec<Request> {
    std::iter::from_fn(|| inbox.requests.try_recv().ok()).collect()
}

fn state(reply: &Reply) -> &str {
    &reply.state
}

#[test]
fn two_matching_windows_do_not_forward_to_an_arbitrary_one() {
    let _serial = serial();
    let w = Windows::new();
    let (first, second) = (w.open("first", "fallout4"), w.open("second", "fallout4"));
    let destinations = discover(&w.directory, "fallout4").unwrap();
    assert!(destinations.len() == 2 && destinations[0].instance_id != destinations[1].instance_id);
    assert!(!forward_link(&w.directory, LINK).unwrap());
    let startup = take_startup(&link());
    assert!(!startup.uncertain);
    let destination = destinations
        .iter()
        .find(|d| d.instance_id == second.instance_id())
        .unwrap();
    let reply = send(destination, &startup, false);
    assert_eq!(state(&reply), "accepted");
    assert!(pending(&first).is_empty());
    let queued = pending(&second);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].link.identity(), ("fallout4", 123, 456));
    assert_eq!(
        queued[0].destination.as_ref().unwrap().context.library_id,
        destination.context.library_id
    );
}

#[test]
fn context_change_rejects_a_stale_selection_without_queuing() {
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    let destination = discover(&w.directory, "fallout4").unwrap().remove(0);
    window
        .publish(&context(&w.root, "fixture", "skyrimspecialedition"), false)
        .unwrap();
    assert_eq!(state(&send(&destination, &request(), false)), "stale");
    assert!(pending(&window).is_empty());
    assert!(discover(&w.directory, "fallout4").unwrap().is_empty());
}

#[test]
fn replayed_delivery_id_across_windows_queues_exactly_once() {
    let w = Windows::new();
    let (first, second) = (w.open("first", "fallout4"), w.open("second", "fallout4"));
    let destinations = discover(&w.directory, "").unwrap();
    let item = request();
    let a = send(&destinations[0], &item, false);
    let b = send(&destinations[1], &item, false);
    assert_eq!(a.instance_id, b.instance_id);
    assert_eq!(pending(&first).len() + pending(&second).len(), 1);
}

#[test]
fn lost_ack_retry_retains_the_delivery_id_and_no_duplicate() {
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    let destination = discover(&w.directory, "").unwrap().remove(0);
    let item = request();
    {
        use std::fs::OpenOptions;
        let mut pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&destination.address)
            .unwrap();
        let message = json!({"command": "deliver", "id": item.id, "context": destination.context, "url": LINK});
        let bytes = message.to_string().into_bytes();
        let mut frame = (bytes.len() as u32).to_le_bytes().to_vec();
        frame.extend(bytes);
        pipe.write_all(&frame).unwrap();
        // Deliberately close without reading the acknowledgement.
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(state(&send(&destination, &item, false)), "accepted");
    let queued = pending(&window);
    assert_eq!(queued.len(), 1);
    window.mark(&queued[0], "delivered").unwrap();
    assert_eq!(state(&send(&destination, &item, true)), "delivered");
    assert!(pending(&window).is_empty());
}

#[test]
fn startup_uncertainty_keeps_the_original_id_and_destination() {
    let _serial = serial();
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    let deliver = |destination: &Destination, item: &Request| {
        assert_eq!(state(&send(destination, item, false)), "accepted");
        Reply::state("uncertain")
    };
    assert!(!forward_link_with(&w.directory, LINK, &deliver).unwrap());
    let item = take_startup(&link());
    assert!(item.uncertain);
    let destination = item.destination.clone().unwrap();
    assert_eq!(destination.instance_id, window.instance_id());
    assert_eq!(state(&send(&destination, &item, true)), "accepted");
    assert_eq!(pending(&window).len(), 1);
}

#[test]
fn a_foreign_link_does_not_reuse_a_pending_startup_request() {
    let _serial = serial();
    let w = Windows::new();
    assert!(!forward_link(&w.directory.join("absent"), LINK).unwrap());
    let other = parse_nxm("nxm://fallout4/mods/1/files/2").unwrap();
    assert_ne!(take_startup(&other).link, link());
    assert!(!forward_link(&w.directory.join("absent"), LINK).unwrap());
    assert_eq!(take_startup(&link()).link, link());
}

#[test]
fn a_crashed_process_record_is_ignored_and_pruned_by_creation_identity() {
    let w = Windows::new();
    let _window = w.open("alive", "fallout4");
    let mut child = std::process::Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let process = from_handle(child.id(), &child).unwrap();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = w.directory.join("nxm-instances").join(format!("{id}.json"));
    let record = json!({"format": 1, "instance_id": id, "address": format!(r"\\.\pipe\ModBox21-Nexus-{id}"),
                        "process": process, "context": context(&w.root, "crashed", "fallout4")});
    std::fs::write(&path, record.to_string()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(path.exists());
    let found = discover(&w.directory, "").unwrap();
    assert_eq!(found.len(), 1);
    assert!(!path.exists());
}

#[test]
fn wrong_process_creation_identity_sends_no_link() {
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    let mut destination = discover(&w.directory, "").unwrap().remove(0);
    let created: u64 = destination.process.created.parse().unwrap();
    destination.process = ProcessIdentity {
        pid: destination.process.pid,
        created: (created + 1).to_string(),
    };
    assert_eq!(state(&send(&destination, &request(), false)), "uncertain");
    assert!(pending(&window).is_empty());
}

#[test]
fn close_removes_the_state_file_and_the_published_record_holds_no_key() {
    let _serial = serial();
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    assert!(forward_link(&w.directory, LINK).unwrap());
    let item = window
        .requests
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert_eq!(item.link.identity(), ("fallout4", 123, 456));
    assert!(!forward_link(&w.directory.join("absent"), LINK).unwrap());
    let state_path = window.state_path().to_owned();
    assert!(
        !std::fs::read_to_string(&state_path)
            .unwrap()
            .contains(&item.link.key)
    );
    for file in walk(&w.directory) {
        let text = std::fs::read_to_string(&file).unwrap();
        for secret in ["fixture-key", "expires", "user_id", "auth", "nxm://"] {
            assert!(
                !text.contains(secret),
                "{} contains {secret}",
                file.display()
            );
        }
        assert!(!text.to_lowercase().contains("apikey"));
    }
    drop(window);
    assert!(!state_path.exists());
}

fn walk(directory: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else if path.extension().is_some_and(|e| e == "json") {
            files.push(path);
        }
    }
    files
}

#[test]
fn a_receipt_must_match_the_request_and_be_complete() {
    let w = Windows::new();
    let window = w.open("fixture", "fallout4");
    let destination = window.destination();
    let item = request();
    let good = serde_json::to_value(send(&destination, &item, false)).unwrap();
    assert!(validate_reply(&good, &item).is_ok());
    let mut other = good.clone();
    other["id"] = json!("f".repeat(32));
    assert!(validate_reply(&other, &item).is_err());
    let mut identity = good.clone();
    identity["identity"] = json!(["fallout4", 1, 2]);
    assert!(validate_reply(&identity, &item).is_err());
    let mut process = good;
    process["process"] = json!({"pid": 0, "created": "1"});
    assert!(validate_reply(&process, &item).is_err());
}

#[test]
fn only_the_owning_window_may_mark_a_receipt() {
    let w = Windows::new();
    let (first, second) = (w.open("first", "fallout4"), w.open("second", "fallout4"));
    let destination = first.destination();
    let item = request();
    assert_eq!(state(&send(&destination, &item, false)), "accepted");
    let error = second.mark(&item, "delivered").unwrap_err();
    assert!(error.to_string().contains("does not own"), "{error}");
    first.mark(&item, "delivered").unwrap();
}

#[test]
fn invalid_discovery_records_are_unavailable() {
    for invalid in ["bad-json", "wrong-format", "relative-library", "oversized"] {
        let w = Windows::new();
        let window = w.open("fixture", "fallout4");
        let path = window.state_path().to_owned();
        let mut data: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        match invalid {
            "bad-json" => std::fs::write(&path, "{").unwrap(),
            "oversized" => std::fs::write(&path, "x".repeat(16385)).unwrap(),
            other => {
                if other == "wrong-format" {
                    data["format"] = json!(99);
                } else {
                    data["context"]["library_root"] = json!("relative");
                }
                std::fs::write(&path, data.to_string()).unwrap();
            }
        }
        assert!(discover(&w.directory, "").unwrap().is_empty(), "{invalid}");
    }
}

#[test]
fn context_validation_and_labels() {
    let good = serde_json::to_value(context(
        Path::new(r"C:\Libraries\Main"),
        "Default",
        "fallout4",
    ))
    .unwrap();
    assert!(Context::validate(&good).is_ok());
    let mut relative = good.clone();
    relative["library_root"] = json!("relative");
    assert!(Context::validate(&relative).is_err());
    let mut game = good.clone();
    game["game"] = json!("notagame");
    assert!(Context::validate(&game).is_err());
    let mut long = good.clone();
    long["profile_name"] = json!("x".repeat(201));
    assert!(
        matches!(Context::validate(&long), Err(Error::Invalid(m)) if m.contains("safety bound"))
    );
    let mut extra = good.clone();
    extra["extra"] = json!(1);
    assert!(Context::validate(&extra).is_err());
    let mut empty = serde_json::to_value(Context::default()).unwrap();
    empty["ready"] = json!(false);
    assert!(Context::validate(&empty).is_ok());
    let destination = Destination {
        instance_id: "a".repeat(32),
        address: String::new(),
        process: ProcessIdentity {
            pid: 1,
            created: "1".into(),
        },
        context: Context {
            target_name: "Steam".into(),
            ..context(Path::new(r"C:\Libraries\Main"), "Default", "fallout4")
        },
    };
    assert_eq!(destination.label(), "Main / Default / Steam");
    let mut bare = destination.clone();
    bare.context.target_name.clear();
    assert_eq!(bare.label(), "Main / Default / No native target");
}

#[test]
fn child_inbox_server() {
    let Ok(directory) = std::env::var("NXM_INBOX_CHILD_DIR") else {
        return;
    };
    let root = Path::new(&directory).join("library");
    let inbox = Inbox::new(
        &Path::new(&directory).join("ipc"),
        Some(context(&root, "child", "fallout4")),
    )
    .unwrap();
    println!("READY {}", inbox.instance_id());
    for line in std::io::stdin().lock().lines() {
        match line.unwrap().as_str() {
            "drain" => {
                let items = pending(&inbox);
                let identities: Vec<_> = items.iter().map(|i| i.link.identity()).collect();
                println!("PENDING {}", json!(identities));
            }
            _ => break,
        }
    }
}

#[test]
fn a_separate_process_receives_a_routed_link() {
    let w = Windows::new();
    let base = w.directory.parent().unwrap().to_owned();
    std::fs::create_dir_all(base.join("library")).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_inbox_server",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NXM_INBOX_CHILD_DIR", &base)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = |prefix: &str| loop {
        let line = lines.next().expect("child output ended").unwrap();
        // The harness prints "test <name> ... " ahead of the first captured line.
        if let Some((_, rest)) = line.split_once(prefix) {
            return rest.trim().to_owned();
        }
    };
    let instance = next("READY ");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let destinations = discover(&w.directory, "fallout4").unwrap();
        assert_eq!(destinations.len(), 1);
        assert_eq!(destinations[0].instance_id, instance);
        assert_ne!(destinations[0].process.pid, std::process::id());
        assert_eq!(
            state(&send(&destinations[0], &request(), false)),
            "accepted"
        );
        writeln!(stdin, "drain").unwrap();
        assert_eq!(next("PENDING "), r#"[["fallout4",123,456]]"#);
    }));
    let _ = writeln!(stdin, "close");
    drop(stdin);
    if child.wait_timeout_or_kill() {
        panic!("child had to be killed");
    }
    result.unwrap();
}

trait WaitOrKill {
    fn wait_timeout_or_kill(&mut self) -> bool;
}

impl WaitOrKill for std::process::Child {
    /// True when the child had to be killed (it is our own process).
    fn wait_timeout_or_kill(&mut self) -> bool {
        for _ in 0..100 {
            if self.try_wait().unwrap().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.kill();
        let _ = self.wait();
        true
    }
}
