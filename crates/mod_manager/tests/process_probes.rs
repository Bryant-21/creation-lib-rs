#![cfg(windows)]
//! Real Windows process, pipe and supervised-reader probes using only disposable children.

use mod_manager::cli_reader::{run_argv_json, run_json};
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::pipe_peers::{current_sid, pipe_peer, pipe_process};
use mod_manager::process_identity::{
    ProcessState, current_process_identity, from_handle, process_state, terminate_owned_process,
};
use mod_manager::read_process::ReadProcess;
use std::os::windows::io::FromRawHandle;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn comspec() -> String {
    std::env::var("COMSPEC").unwrap()
}

/// A child that lives for ~30 s unless terminated; the guard reaps only this child.
struct Sleeper(Child);
impl Sleeper {
    fn new() -> Self {
        Self(
            Command::new(comspec())
                .args(["/c", "ping -n 30 127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn wrong_creation_is_reused_and_termination_needs_the_matching_handle() {
    let mut sleeper = Sleeper::new();
    let identity = from_handle(sleeper.0.id(), &sleeper.0).unwrap();
    assert_eq!(process_state(&identity).unwrap(), ProcessState::Alive);
    let mut wrong = identity.clone();
    wrong.created = (identity.created.parse::<u64>().unwrap() + 1).to_string();
    assert_eq!(process_state(&wrong).unwrap(), ProcessState::Reused);
    let error = terminate_owned_process(&mut sleeper.0, &wrong).unwrap_err();
    assert!(error.to_string().contains("termination refused"));
    assert!(sleeper.0.try_wait().unwrap().is_none());
    assert!(terminate_owned_process(&mut sleeper.0, &identity).unwrap());
    sleeper.0.wait().unwrap();
    assert!(!terminate_owned_process(&mut sleeper.0, &identity).unwrap());
    assert!(matches!(
        process_state(&identity).unwrap(),
        ProcessState::Exited | ProcessState::Reused
    ));
}

#[test]
fn pipe_peers_verify_account_and_identity() {
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE};
    assert!(current_sid().unwrap().starts_with("S-1-"));
    assert_eq!(pipe_process(std::process::id()).unwrap(), current_process_identity().unwrap());
    let name = format!(r"\\.\pipe\mod_manager_t2a_{}", std::process::id());
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: valid NUL-terminated name; the handle is closed at the end.
    let server = unsafe { CreateNamedPipeW(wide.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE, 1, 512, 512, 0, std::ptr::null()) };
    assert!(!server.is_null() && server as isize != -1);
    let client = std::fs::OpenOptions::new().read(true).write(true).open(&name).unwrap();
    unsafe { ConnectNamedPipe(server, std::ptr::null_mut()) };
    let own = current_process_identity().unwrap();
    assert_eq!(pipe_peer(&client, true).unwrap(), own);
    let server_end = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(server) });
    assert_eq!(pipe_peer(&*server_end, false).unwrap(), own);
    unsafe { windows_sys::Win32::Foundation::CloseHandle(server) };
}

fn argv(arguments: &[&str]) -> Vec<String> {
    std::iter::once(comspec()).chain(arguments.iter().map(|v| v.to_string())).collect()
}

fn run(arguments: &[&str], cancel: &CancelToken, max_bytes: u64, timeout: Duration) -> mod_manager::error::Result<serde_json::Value> {
    let op = Op { cancel, progress: &NoProgress, checkpoint: &NoCheckpoint };
    run_argv_json(&argv(arguments), &op, max_bytes, timeout)
}

#[test]
fn reader_enforces_timeout_cancel_and_output_bound() {
    let slow = ["/c", "ping -n 30 127.0.0.1"];
    let started = Instant::now();
    let error = run(&slow, &CancelToken::new(), 1024, Duration::from_millis(300)).unwrap_err();
    assert_eq!(error.to_string(), "modkit metadata inspection exceeded its time limit.");
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        trigger.cancel();
    });
    let error = run(&slow, &cancel, 1024, Duration::from_secs(20)).unwrap_err();
    canceller.join().unwrap();
    assert!(error.is_cancelled());
    let error = run(&["/c", "ping -n 30 127.0.0.1"], &CancelToken::new(), 8, Duration::from_secs(10)).unwrap_err();
    assert_eq!(error.to_string(), "modkit metadata output exceeded its safety limit.");
    assert!(started.elapsed() < Duration::from_secs(15), "cleanup must not wait for the 30 s children");
}

#[test]
fn close_kills_the_tree_promptly_and_poll_reports_exit() {
    let output = tempfile::tempfile().unwrap();
    let errors = tempfile::tempfile().unwrap();
    let mut slow = ReadProcess::new(&argv(&["/c", "ping -n 30 127.0.0.1"]), &output, &errors).unwrap();
    assert_eq!(slow.poll().unwrap(), None);
    let started = Instant::now();
    slow.close().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let mut quick = ReadProcess::new(&argv(&["/c", "exit 7"]), &output, &errors).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(code) = quick.poll().unwrap() {
            break code;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(code, 7);
    quick.close().unwrap();
}

#[test]
fn json_reader_accepts_only_read_only_commands() {
    let op = Op::none();
    for command in [&["esp", "new", "generated.esp"][..], &["archive", "extract-all", "fixture.ba2"], &["esp", "header", "fixture", "--output", "outside"]] {
        let error = run_json(command, "", &op).unwrap_err();
        assert!(error.to_string().contains("read-only"), "{command:?}");
    }
}
