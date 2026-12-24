#![cfg(windows)]
//! Supervision of disposable children through a kernel32-only `Native`, plus `#[ignore]`
//! probes against the real MBVFS build.

use mod_manager::error::{Error, Result};
use mod_manager::process_identity::{ProcessIdentity, ProcessState, process_state};
use mod_manager::process_supervision::{CreateArgs, Native, Vfs};
use std::collections::BTreeMap;
use std::os::windows::process::CommandExt;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Plain;
impl Native for Plain {
    fn create_process(&self, args: &mut CreateArgs) -> bool {
        args.create_process_w()
    }
}

fn comspec() -> String {
    std::env::var("COMSPEC").unwrap()
}

fn cmd(script: &str) -> Vec<String> {
    vec![comspec(), "/c".into(), script.into()]
}

fn ping() -> Vec<String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    vec![format!("{root}\\System32\\PING.EXE"), "-n".into(), "30".into(), "127.0.0.1".into()]
}

fn vfs() -> Vfs {
    Vfs::with_native(Box::new(Plain), "vfs-session")
}

fn configured() -> (tempfile::TempDir, Vfs) {
    let dir = tempfile::tempdir().unwrap();
    let owner = dir.path().join("manager");
    std::fs::create_dir_all(&owner).unwrap();
    let mut vfs = vfs();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[]).unwrap();
    (dir, vfs)
}

fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}

#[test]
fn identity_is_persisted_while_the_child_is_still_suspended() {
    let (_owner, mut vfs) = configured();
    let events = Mutex::new(Vec::new());
    let persist = |pid: u32, token: Option<&ProcessIdentity>| -> Result<()> {
        let token = token.unwrap().clone();
        assert_eq!(token.pid, pid);
        let state = process_state(&token)?;
        events.lock().unwrap().push((pid, state));
        Ok(())
    };
    let pid = vfs.start(&cmd("exit 7"), Path::new("C:\\"), Some(&persist), None).unwrap();
    assert_eq!(*events.lock().unwrap(), [(pid, ProcessState::Alive)]);
    assert!(vfs.wait_for_root(10_000).unwrap());
    assert_eq!(vfs.exit_code().unwrap(), Some(7));
    assert!(wait_until(|| vfs.running_processes().unwrap().is_empty()));
    assert!(!vfs.identity_unverified());
}

#[test]
fn a_failing_persist_never_resumes_the_child_and_close_reaps_it() {
    let (_owner, mut vfs) = configured();
    let seen = Mutex::new(None);
    let refuse = |_: u32, token: Option<&ProcessIdentity>| -> Result<()> {
        *seen.lock().unwrap() = token.cloned();
        Err(Error::cancelled())
    };
    let error = vfs.start(&ping(), Path::new("C:\\"), Some(&refuse), None).unwrap_err();
    assert!(error.is_cancelled());
    let token = seen.lock().unwrap().clone().unwrap();
    assert!(!vfs.wait_for_root(300).unwrap(), "the suspended child must not run");
    assert_eq!(process_state(&token).unwrap(), ProcessState::Alive);
    vfs.close();
    assert!(wait_until(|| process_state(&token).unwrap() != ProcessState::Alive));
    vfs.close();
}

#[test]
fn environment_overrides_replace_inherited_names_case_insensitively() {
    let (_owner, mut vfs) = configured();
    let environment = BTreeMap::from([("path".to_owned(), "X".to_owned()), ("Vfs_Case".into(), "yes".into())]);
    let script = "if %PATH%%VFS_CASE%==Xyes (exit 0) else (exit 3)";
    vfs.start(&cmd(script), Path::new("C:\\"), None, Some(&environment)).unwrap();
    assert!(vfs.wait_for_root(10_000).unwrap());
    assert_eq!(vfs.exit_code().unwrap(), Some(0));
}

#[test]
fn running_processes_reports_only_members_of_this_job_and_close_kills_them() {
    let (_owner, mut vfs) = configured();
    let pid = vfs.start(&ping(), Path::new("C:\\"), None, None).unwrap();
    let running = vfs.running_processes().unwrap();
    assert_eq!(running.iter().map(|t| t.pid).collect::<Vec<_>>(), [pid]);
    // observed twice stays one retained entry and one reported identity per call
    assert_eq!(vfs.running_processes().unwrap(), running);
    assert_eq!(vfs.exit_code().unwrap(), Some(259));
    vfs.close();
    assert!(wait_until(|| process_state(&running[0]).unwrap() != ProcessState::Alive));
}

fn project_with_owner(owner: &Path) -> Vfs {
    let mut vfs = vfs();
    vfs.configure(owner, &owner.join("session").join("filespace.txt"), &[]).unwrap();
    vfs
}

#[test]
fn project_filespace_writes_a_utf16_manifest_before_starting() {
    let temp = tempfile::tempdir().unwrap();
    let (owner, game, source) = (
        temp.path().join("manager"),
        temp.path().join("game"),
        temp.path().join("high"),
    );
    for dir in [&owner, &game, &source, &owner.join("output")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mut vfs = vfs();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[game.clone()]).unwrap();
    vfs.link_directory(&owner.join("output"), &game.join("Data"), true).unwrap();
    vfs.link_file(&source.join("mod.txt"), &game.join("Data").join("mod.txt")).unwrap();
    vfs.start(&cmd("exit 0"), temp.path(), None, None).unwrap();
    assert!(vfs.wait_for_root(10_000).unwrap());
    let bytes = std::fs::read(owner.join("session").join("filespace.txt")).unwrap();
    let units: Vec<u16> = bytes.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let text = String::from_utf16(&units).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "MBVFS1");
    assert_eq!(lines[1], "session\tvfs-session");
    assert!(lines[2].starts_with("owner\t"));
    let protect = |p: &PathBuf| format!("protect\t{}", p.display());
    assert!(lines.contains(&protect(&game).as_str()));
    assert!(lines.contains(&protect(&source).as_str()), "outside-owner file sources are protected");
    assert!(lines.iter().any(|l| l.starts_with("file\t") && l.ends_with("mod.txt")));
    assert!(lines.iter().any(|l| l.starts_with("mount\t") && l.contains("output")));
}

#[test]
fn project_filespace_refuses_unowned_or_ambiguous_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("manager");
    std::fs::create_dir_all(&owner).unwrap();
    let mut vfs = vfs();
    let error = vfs.configure(&owner, &temp.path().join("elsewhere.txt"), &[]).unwrap_err();
    assert!(error.to_string().contains("manager-owned"));
    let mut vfs = project_with_owner(&owner);
    assert!(vfs.link_directory(&owner, temp.path(), false).unwrap_err().to_string().contains("owned output"));
    let outside = temp.path().join("outside");
    assert!(vfs.link_directory(&outside, temp.path(), true).unwrap_err().to_string().contains("inside the manager owner"));
    let mut vfs = Vfs::with_native(Box::new(Plain), "bad\tsession");
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[]).unwrap();
    let error = vfs.start(&cmd("exit 0"), temp.path(), None, None).unwrap_err();
    assert!(error.to_string().contains("control characters"), "{error}");
    let unconfigured = self::vfs().start(&cmd("exit 0"), temp.path(), None, None).unwrap_err();
    assert!(unconfigured.to_string().contains("Configure filespace ownership"));
}

/// Needs `MODBOX_NATIVE_ROOT` with modbox_vfs.dll and modbox_vfs_fixture.exe.
#[test]
#[ignore = "needs the native MBVFS build"]
fn project_vfs_probe() {
    let root = PathBuf::from(std::env::var("MODBOX_NATIVE_ROOT").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let (game, high, owner) = (temp.path().join("game"), temp.path().join("high"), temp.path().join("manager"));
    let (data, output) = (game.join("Data"), owner.join("output"));
    for dir in [&data, &high, &output] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(data.join("base.txt"), "game").unwrap();
    std::fs::write(game.join("root.txt"), "root").unwrap();
    std::fs::write(data.join("shared.txt"), "physical").unwrap();
    std::fs::write(high.join("shared.txt"), "winning").unwrap();
    std::fs::write(high.join("mod.txt"), "only").unwrap();
    let protected: Vec<(PathBuf, Vec<u8>)> = [&data.join("base.txt"), &game.join("root.txt"), &data.join("shared.txt"), &high.join("shared.txt"), &high.join("mod.txt")]
        .into_iter()
        .map(|p| (p.clone(), std::fs::read(p).unwrap()))
        .collect();
    let mut vfs = Vfs::project(&root, &uuid::Uuid::new_v4().simple().to_string()).unwrap();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[game.clone(), high.clone()]).unwrap();
    vfs.link_directory(&output, &data, true).unwrap();
    vfs.link_directory(&owner.join("game-root"), &game, true).unwrap();
    vfs.link_file(&high.join("shared.txt"), &data.join("shared.txt")).unwrap();
    vfs.link_file(&high.join("mod.txt"), &data.join("virtual").join("mod.txt")).unwrap();
    std::fs::write(output.join("snapshot.ini"), "original owned snapshot").unwrap();
    vfs.link_file(&output.join("snapshot.ini"), &game.join("Settings.ini")).unwrap();
    let report = owner.join("result.json");
    let argv = vec![
        root.join("modbox_vfs_fixture.exe").to_string_lossy().into_owned(),
        "probe".into(),
        data.to_string_lossy().into_owned(),
        high.to_string_lossy().into_owned(),
        report.to_string_lossy().into_owned(),
    ];
    vfs.start(&argv, temp.path(), None, None).unwrap();
    assert!(vfs.wait_for_root(60_000).unwrap(), "Native fixture did not finish");
    let checks = std::fs::read_to_string(&report).unwrap_or_default();
    assert_eq!(vfs.exit_code().unwrap(), Some(0), "{checks}");
    for (path, bytes) in &protected {
        assert_eq!(&std::fs::read(path).unwrap(), bytes, "{} changed", path.display());
    }
    assert_eq!(std::fs::read_to_string(output.join("snapshot.ini")).unwrap(), "owned snapshot write");
    assert!(!game.join("Settings.ini").exists());
    assert_eq!(std::fs::read(owner.join("game-root").join("ScreenShot1.png")).unwrap(), b"png");
    assert!(!game.join("ScreenShot1.png").exists());
}

/// `--hide` tombstones: a file mapping whose source never exists hides the real Data file.
/// Needs `MODBOX_NATIVE_ROOT` with modbox_vfs.dll.
#[test]
#[ignore = "needs the native MBVFS build"]
fn project_vfs_tombstone_hides_a_real_file() {
    let root = PathBuf::from(std::env::var("MODBOX_NATIVE_ROOT").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let (data, owner) = (temp.path().join("game").join("Data"), temp.path().join("manager"));
    for dir in [&data, &owner.join("output")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(data.join("hidden.dll"), "base").unwrap();
    std::fs::write(data.join("keep.dll"), "base").unwrap();
    let mut vfs = Vfs::project(&root, &uuid::Uuid::new_v4().simple().to_string()).unwrap();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[temp.path().join("game")]).unwrap();
    vfs.link_directory(&owner.join("output"), &data, true).unwrap();
    vfs.link_file(&owner.join("hidden").join("hidden.dll"), &data.join("hidden.dll")).unwrap();
    let (d, list) = (data.display(), temp.path().join("list.txt"));
    let script = format!(
        // Unquoted: argv quoting escapes inner quotes as \", which cmd does not understand.
        r"dir /b {d}\*.dll > {} & if exist {d}\hidden.dll (exit 3) & type {d}\hidden.dll >nul 2>&1 && exit 4 & exit 0",
        list.display()
    );
    vfs.start(&cmd(&script), temp.path(), None, None).unwrap();
    assert!(vfs.wait_for_root(30_000).unwrap());
    assert_eq!(vfs.exit_code().unwrap(), Some(0), "hidden.dll was visible to the child");
    let listed = std::fs::read_to_string(&list).unwrap();
    assert!(listed.contains("keep.dll") && !listed.contains("hidden.dll"), "{listed}");
    assert_eq!(std::fs::read(data.join("hidden.dll")).unwrap(), b"base");
    assert!(!owner.join("hidden").exists());
}

/// A rename flushes the overlay's state to disk only when it changes what is hidden: a save over a file the
/// overlay owns does not, moving a game file away does.
/// Needs `MODBOX_NATIVE_ROOT` with modbox_vfs.dll.
#[test]
#[ignore = "needs the native MBVFS build"]
fn project_vfs_rename_journals_only_hidden_names() {
    let root = PathBuf::from(std::env::var("MODBOX_NATIVE_ROOT").unwrap());
    let run = |script: &str| {
        let temp = tempfile::tempdir().unwrap();
        let (data, owner) = (temp.path().join("game").join("Data"), temp.path().join("manager"));
        for dir in [&data, &owner.join("output")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(data.join("base.txt"), "base").unwrap();
        let mut vfs = Vfs::project(&root, &uuid::Uuid::new_v4().simple().to_string()).unwrap();
        vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[temp.path().join("game")]).unwrap();
        vfs.link_directory(&owner.join("output"), &data, true).unwrap();
        vfs.start(&cmd(&script.replace("{d}", &data.display().to_string())), temp.path(), None, None).unwrap();
        assert!(vfs.wait_for_root(30_000).unwrap());
        assert_eq!(vfs.exit_code().unwrap(), Some(0), "{script}");
        assert_eq!(std::fs::read(data.join("base.txt")).unwrap(), b"base");
        assert!(!owner.join(".filespace-state").join("rename.bin").exists());
        (owner.join(".filespace-state").join("namespace.bin").exists(), temp)
    };
    let (flushed, temp) = run(
        r"echo one>{d}\s.tmp& move /y {d}\s.tmp {d}\s.txt >nul& echo two>{d}\s.tmp& move /y {d}\s.tmp {d}\s.txt >nul& if exist {d}\s.tmp (exit 3) & findstr two {d}\s.txt >nul || exit 4 & exit 0",
    );
    assert!(!flushed);
    assert_eq!(std::fs::read_to_string(temp.path().join("manager/output/s.txt")).unwrap().trim(), "two");
    let (flushed, _temp) = run(
        r"move {d}\base.txt {d}\moved.txt >nul& if exist {d}\base.txt (exit 3) & findstr base {d}\moved.txt >nul || exit 4 & exit 0",
    );
    assert!(flushed);
}

/// Deletes, renames and copy-on-write of files the game folder and mods provide.
/// Needs `MODBOX_NATIVE_ROOT` with modbox_vfs.dll and modbox_vfs_fixture.exe.
#[test]
#[ignore = "needs the native MBVFS build"]
fn project_vfs_mutations() {
    let root = PathBuf::from(std::env::var("MODBOX_NATIVE_ROOT").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let (game, high, owner) = (temp.path().join("game"), temp.path().join("high"), temp.path().join("manager"));
    let (data, staging, output) = (game.join("Data"), game.join("Temp"), owner.join("output"));
    for dir in [&data.join("tree").join("nested"), &data.join("empty"), &staging, &high, &output, &owner.join("staging")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mut vfs = Vfs::project(&root, &uuid::Uuid::new_v4().simple().to_string()).unwrap();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[game.clone(), high.clone()]).unwrap();
    vfs.link_directory(&output, &data, true).unwrap();
    vfs.link_directory(&owner.join("staging"), &staging, true).unwrap();
    for (name, text) in [("delete.txt", "winner"), ("atomic.txt", "original atomic"), ("rename.txt", "original rename")] {
        std::fs::write(data.join(name), "lower").unwrap();
        std::fs::write(high.join(name), text).unwrap();
        vfs.link_file(&high.join(name), &data.join(name)).unwrap();
    }
    std::fs::write(high.join("winner.txt"), "tree winner").unwrap();
    vfs.link_file(&high.join("winner.txt"), &data.join("tree").join("winner.txt")).unwrap();
    for (name, text) in [
        ("tree/base.txt", "tree base"),
        ("tree/nested/child.txt", "nested child"),
        ("sharing.txt", "sharing original"),
        ("cancel.txt", "cancel original"),
        ("onclose.txt", "onclose original"),
    ] {
        std::fs::write(data.join(name), text).unwrap();
    }
    let report = owner.join("result.json");
    let mut argv = vec![root.join("modbox_vfs_fixture.exe").to_string_lossy().into_owned(), "mutations".into()];
    argv.extend([&data, &staging, &report].map(|p| p.to_string_lossy().into_owned()));
    vfs.start(&argv, temp.path(), None, None).unwrap();
    assert!(vfs.wait_for_root(60_000).unwrap(), "Native fixture did not finish");
    let checks = std::fs::read_to_string(&report).unwrap_or_default();
    assert_eq!(vfs.exit_code().unwrap(), Some(0), "{checks}");
    assert_eq!(std::fs::read(data.join("rename.txt")).unwrap(), b"lower");
    assert_eq!(std::fs::read(high.join("rename.txt")).unwrap(), b"original rename");
}

/// Needs `MODBOX_NATIVE_ROOT` with modbox_vfs.dll and modbox_window_fixture.exe.
#[test]
#[ignore = "needs the native MBVFS build and a desktop session"]
fn window_isolation_probe() {
    let root = PathBuf::from(std::env::var("MODBOX_NATIVE_ROOT").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("Fallout4.exe");
    std::fs::copy(root.join("modbox_window_fixture.exe"), &game).unwrap();
    // The check needs a foreign game-named window (must be hidden) and an unrelated one (must stay visible).
    let token = uuid::Uuid::new_v4().simple().to_string();
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let event = |name: &str| unsafe { CreateEventW(std::ptr::null(), 1, 0, wide(name).as_ptr()) };
    let stop_name = format!("Local\\ModBoxStop{token}");
    let stop = event(&stop_name);
    let mut servers = Vec::new();
    for (index, (exe, class)) in [(game.clone(), "ModBoxGameWindow"), (root.join("modbox_window_fixture.exe"), "ModBoxOtherWindow")].into_iter().enumerate() {
        let ready_name = format!("Local\\ModBoxReady{token}{index}");
        let ready = event(&ready_name);
        servers.push(
            std::process::Command::new(exe)
                .args(["server", class, &ready_name, &stop_name])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .spawn()
                .unwrap(),
        );
        assert_eq!(unsafe { WaitForSingleObject(ready, 10_000) }, 0, "hidden fixture window failed to initialize");
        unsafe { CloseHandle(ready) };
    }
    let owner = temp.path().join("manager");
    std::fs::create_dir_all(&owner).unwrap();
    let mut vfs = Vfs::project(&root, &uuid::Uuid::new_v4().simple().to_string()).unwrap();
    vfs.configure(&owner, &owner.join("session").join("filespace.txt"), &[]).unwrap();
    let argv = vec![game.to_string_lossy().into_owned(), "check".into()];
    vfs.start(&argv, temp.path(), None, None).unwrap();
    let finished = vfs.wait_for_root(10_000).unwrap();
    let code = vfs.exit_code().unwrap();
    vfs.close();
    unsafe { SetEvent(stop) };
    for mut server in servers {
        assert!(server.wait().unwrap().success(), "fixture window server failed");
    }
    unsafe { CloseHandle(stop) };
    assert!(finished);
    assert_eq!(code, Some(0), "window isolation fixture failed");
}
