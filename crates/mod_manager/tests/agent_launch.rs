mod common;
mod runtime_support;
mod controller_support;
mod agent_support;

use mod_manager::agent::LaunchOptions;
use controller_support::message;
use agent_support::{buildable, library_fixture};

#[test]
fn a_held_mcp_port_fails_before_anything_starts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, root) = library_fixture(dir.path());
    buildable(&mut agent, dir.path());
    let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    let options = LaunchOptions { mcp_port: Some(port), dry_run: true, ..LaunchOptions::default() };
    let error = message(agent.launch(&root, "Default", "f4se", &options));
    assert!(error.contains(&format!("MCP port {port} is already in use")), "{error}");
    drop(held);
    assert!(agent.launch(&root, "Default", "f4se", &options).is_ok());
}

/// Every library file outside `runtime/` (where a dry run writes its session mappings).
fn stored_state(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path == root.join("runtime") {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn launch_overrides_resolve_mods_and_plugins_without_touching_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, root) = library_fixture(dir.path());
    buildable(&mut agent, dir.path());
    for name in ["Alpha", "Beta", "Gamma"] {
        let created = agent.empty_mod(&root, "Default", name, "").unwrap();
        let path = std::path::PathBuf::from(created["path"].as_str().unwrap());
        std::fs::write(path.join(format!("{name}.esp")), "TES4").unwrap();
    }
    let dev = dir.path().join("DevBuild");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(dev.join("Dev.esp"), "TES4").unwrap();
    let modlist = dir.path().join("modlist.txt");
    std::fs::write(&modlist, "# MO2\n+Gamma\n-Beta\n*DLC: Automatron\n+Alpha\n+Tools_separator\n").unwrap();
    let plugins = dir.path().join("plugins.txt");
    std::fs::write(&plugins, "*Gamma.esp\nAlpha.esp\n*Dev.esp\n").unwrap();
    let before = stored_state(&root);
    let options = LaunchOptions {
        dry_run: true,
        mods: Some(modlist.clone()),
        plugins: Some(plugins.clone()),
        add_mods: vec![dev.clone()],
        ..LaunchOptions::default()
    };
    let result = agent.launch(&root, "Default", "f4se", &options).unwrap();
    let mods: Vec<&str> = result["mods"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!(mods, ["DevBuild", "Gamma", "Alpha"]);
    let order: Vec<(String, bool)> = result["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap().to_owned(), p["enabled"].as_bool().unwrap()))
        .collect();
    assert_eq!(order, [("Gamma.esp".into(), true), ("Alpha.esp".into(), false), ("Dev.esp".into(), true)]);
    assert_eq!(stored_state(&root), before, "an override launch changed stored library state");

    let unknown = LaunchOptions { enable: vec!["Nope".into()], disable: vec!["Beta".into()], ..options.clone() };
    let error = message(agent.launch(&root, "Default", "f4se", &unknown));
    assert!(error.contains("Unknown mods for this launch: Nope"), "{error}");
    let allowed = LaunchOptions { allow_missing: true, ..unknown };
    assert!(agent.launch(&root, "Default", "f4se", &allowed).is_ok());
    let missing_plugin = dir.path().join("missing.txt");
    std::fs::write(&missing_plugin, "*Ghost.esp\n").unwrap();
    let ghost = LaunchOptions { plugins: Some(missing_plugin), ..options };
    let error = message(agent.launch(&root, "Default", "f4se", &ghost));
    assert!(error.contains("Unknown plugins for this launch: Ghost.esp"), "{error}");
    assert_eq!(stored_state(&root), before);
}

#[test]
fn hide_drops_base_game_and_mod_files_from_the_launch() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, root) = library_fixture(dir.path());
    buildable(&mut agent, dir.path());
    let plugins = dir.path().join("game/Data/F4SE/Plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    for name in ["HighFPSPhysicsFix.dll", "HighFPSPhysicsFix.ini", "Keep.dll"] {
        std::fs::write(plugins.join(name), "base").unwrap();
    }
    let created = agent.empty_mod(&root, "Default", "Provider", "").unwrap();
    let source = std::path::PathBuf::from(created["path"].as_str().unwrap()).join("F4SE/Plugins");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("Modded.dll"), "mod").unwrap();
    std::fs::write(source.join("Kept.dll"), "mod").unwrap();
    let options = LaunchOptions {
        dry_run: true,
        hide: vec![
            "F4SE\\Plugins\\HighFPSPhysicsFix.dll".into(),
            "f4se/plugins/*.ini".into(),
            "**/modded.DLL".into(),
        ],
        ..LaunchOptions::default()
    };
    let result = agent.launch(&root, "Default", "f4se", &options).unwrap();
    let hidden: Vec<&str> = result["hidden"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(hidden, ["F4SE/Plugins/HighFPSPhysicsFix.dll", "F4SE/Plugins/HighFPSPhysicsFix.ini", "F4SE/Plugins/Modded.dll"]);
    let mapped: Vec<&str> =
        result["mappings"]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert!(mapped.contains(&"Data/F4SE/Plugins/Kept.dll") && !mapped.contains(&"Data/F4SE/Plugins/Modded.dll"), "{mapped:?}");
    assert!(plugins.join("HighFPSPhysicsFix.dll").is_file(), "the game folder was touched");

    let unmatched = LaunchOptions { hide: vec!["F4SE/Plugins/Nothing*.dll".into()], ..options.clone() };
    let error = message(agent.launch(&root, "Default", "f4se", &unmatched));
    assert!(error.contains("Unknown hide paths for this launch: F4SE/Plugins/Nothing*.dll"), "{error}");
    assert!(agent.launch(&root, "Default", "f4se", &LaunchOptions { allow_missing: true, ..unmatched }).is_ok());
    let escape = LaunchOptions { hide: vec!["../Fallout4.exe".into()], ..options };
    assert!(agent.launch(&root, "Default", "f4se", &escape).is_err());
}

/// A caller reading `modkit`'s stdout through a pipe must see EOF when `modkit` exits, even
/// though the helper (and the game it owns) keeps running.
#[cfg(windows)]
#[test]
fn a_spawned_helper_does_not_hold_the_callers_stdout_pipe() {
    const ROLE: &str = "MODBOX_PIPE_PROBE_SESSION";
    if let Ok(session) = std::env::var(ROLE) {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let argv = [format!(r"{system}\System32\cmd.exe"), "/c".into(), "ping -n 6 127.0.0.1".into()];
        mod_manager::agent::detached_spawn(&argv, std::path::Path::new(&session)).unwrap();
        return;
    }
    let session = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_spawned_helper_does_not_hold_the_callers_stdout_pipe", "--nocapture"])
        .env(ROLE, session.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(elapsed < std::time::Duration::from_secs(3), "stdout stayed open for {elapsed:?} after the caller exited");
}

/// `stop` kills the helper before it can write its last report, so `stop` records the end itself.
#[cfg(windows)]
#[test]
fn a_stopped_session_leaves_a_final_record() {
    let dir = tempfile::tempdir().unwrap();
    let agent = agent_support::agent(dir.path());
    let mut helper = std::process::Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let identity = mod_manager::process_identity::from_handle(helper.id(), &helper).unwrap();
    let session = dir.path().join("runtime/sessions/stopped");
    std::fs::create_dir_all(&session).unwrap();
    let running = serde_json::json!({"state": "running", "helper_pid": helper.id(), "helper_identity": identity});
    std::fs::write(session.join("status.json"), running.to_string()).unwrap();
    let stopped = agent.stop(dir.path(), helper.id(), 10.0);
    helper.kill().ok();
    helper.wait().unwrap();
    assert_eq!(stopped.unwrap()["liveness"], "exited");
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(session.join("status.json")).unwrap()).unwrap();
    assert_eq!(record["state"], "interrupted");
    assert_eq!(record["helper_pid"], helper.id());
    assert!(agent.status(dir.path(), None).unwrap()["sessions"].as_array().unwrap().is_empty());
}
