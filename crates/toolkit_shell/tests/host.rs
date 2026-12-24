use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use dear_app::imgui::Ui;
use mk_core::settings::ToolkitSettings;
use serde_json::{Map, Value, json};
use toolkit_shell::dock::DockWindow;
use toolkit_shell::host::{QuitStatus, ToolkitHost};
use toolkit_shell::workspace::{ExitVote, InitCx, Placeholder, Workspace};

type Events = Rc<RefCell<Vec<String>>>;

struct Fake {
    id: &'static str,
    events: Events,
    state: Rc<RefCell<Option<u64>>>,
    fail_init: Rc<RefCell<bool>>,
    open_result: Rc<RefCell<Option<bool>>>,
    drop_result: bool,
    applied: Rc<RefCell<Map<String, Value>>>,
}

struct Handles {
    state: Rc<RefCell<Option<u64>>>,
    votes: Rc<RefCell<Vec<ExitVote>>>,
    fail_init: Rc<RefCell<bool>>,
    open_result: Rc<RefCell<Option<bool>>>,
    applied: Rc<RefCell<Map<String, Value>>>,
}

fn fake(id: &'static str, events: &Events) -> (Box<dyn Workspace>, Handles) {
    let handles = Handles {
        state: Rc::default(),
        votes: Rc::default(),
        fail_init: Rc::default(),
        open_result: Rc::default(),
        applied: Rc::default(),
    };
    let workspace = Fake {
        id,
        events: events.clone(),
        state: handles.state.clone(),
        fail_init: handles.fail_init.clone(),
        open_result: handles.open_result.clone(),
        drop_result: id == "droppy",
        applied: handles.applied.clone(),
    };
    (Box::new(workspace), handles)
}

impl Fake {
    fn log(&self, what: &str) {
        self.events.borrow_mut().push(format!("{}:{what}", self.id));
    }
}

impl Workspace for Fake {
    fn id(&self) -> &str {
        self.id
    }
    fn name(&self) -> &str {
        self.id
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        Vec::new()
    }
    fn draw_window(&mut self, _: &Ui, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn initialize(&mut self, _: &mut InitCx<'_, '_>) -> anyhow::Result<()> {
        self.log("init");
        if *self.fail_init.borrow() {
            anyhow::bail!("init failed");
        }
        Ok(())
    }
    fn on_activate(&mut self) {
        self.log("activate");
    }
    fn on_deactivate(&mut self) {
        self.log("deactivate");
    }
    fn cleanup(&mut self) {
        self.log("cleanup");
    }
    fn settings_defaults(&self) -> Map<String, Value> {
        json!({"zoom": 2, "name": "default"}).as_object().unwrap().clone()
    }
    fn apply_settings(&mut self, settings: &Map<String, Value>) {
        *self.applied.borrow_mut() = settings.clone();
    }
    fn collect_settings(&self) -> Map<String, Value> {
        json!({"zoom": 9}).as_object().unwrap().clone()
    }
    fn open_file(&mut self, path: &Path) -> anyhow::Result<bool> {
        self.log(&format!("open {}", path.display()));
        match *self.open_result.borrow() {
            Some(result) => Ok(result),
            None => anyhow::bail!("rejected"),
        }
    }
    fn handle_file_drop(&mut self, _: &[PathBuf], _: [f32; 2]) -> bool {
        self.drop_result
    }
    fn exit_state(&self) -> Option<u64> {
        *self.state.borrow()
    }
    fn confirm_exit(&mut self, _: &Ui) -> ExitVote {
        unreachable!("tests drive confirm_quit_with")
    }
    fn reset_exit_confirmation(&mut self) {
        self.log("reset");
    }
}

fn settings(dir: &tempfile::TempDir) -> ToolkitSettings {
    ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"))
}

fn host_of(names: &[&'static str]) -> (ToolkitHost, Vec<Handles>, Events, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let events = Events::default();
    let (workspaces, handles): (Vec<_>, Vec<_>) = names.iter().map(|id| fake(id, &events)).unzip();
    (ToolkitHost::new(settings(&dir), workspaces), handles, events, dir)
}

fn count(events: &Events, entry: &str) -> usize {
    events.borrow().iter().filter(|e| *e == entry).count()
}

#[test]
fn defaults_fill_and_indexes_are_injected() {
    let (host, handles, _, _dir) = host_of(&["a"]);
    let applied = handles[0].applied.borrow();
    assert_eq!(applied["zoom"], 2);
    assert_eq!(applied["indexes"], Value::Object(host.settings().indexes()));
    assert_eq!(host.settings().get_workspace_settings("a")["name"], "default");
    assert!(!host.settings().get_workspace_settings("a").contains_key("indexes"));
}

#[test]
fn switch_initializes_lazily_once_and_orders_hooks() {
    let (mut host, _, events, dir) = host_of(&["a", "b"]);
    assert!(events.borrow().is_empty());
    host.switch_workspace("a", true).unwrap();
    host.switch_workspace("b", true).unwrap();
    host.switch_workspace("a", true).unwrap();
    host.switch_workspace("a", true).unwrap();
    assert_eq!(
        *events.borrow(),
        ["a:init", "a:activate", "b:init", "a:deactivate", "b:activate", "b:deactivate", "a:activate"]
    );
    assert_eq!(host.active_id(), Some("a"));
    assert_eq!(settings(&dir).active_workspace, "a");
}

#[test]
fn unknown_and_failed_init_leave_the_active_workspace() {
    let (mut host, handles, events, _dir) = host_of(&["a", "b"]);
    host.switch_workspace("a", false).unwrap();
    assert!(host.switch_workspace("zzz", true).is_err());
    *handles[1].fail_init.borrow_mut() = true;
    assert!(host.switch_workspace("b", true).is_err());
    assert_eq!(host.active_id(), Some("a"));
    assert_eq!(count(&events, "a:deactivate"), 0);
    *handles[1].fail_init.borrow_mut() = false;
    host.switch_workspace("b", true).unwrap();
    assert_eq!(count(&events, "b:init"), 2);
}

fn resolver(path: &str) -> Option<(String, String)> {
    if path.starts_with("nxm:") || path.ends_with(".zip") {
        Some(("mod_manager".into(), path.into()))
    } else if path.ends_with(".nif") {
        Some(("nif".into(), path.into()))
    } else {
        None
    }
}

fn launch_host(path: &str, saved: &str) -> (ToolkitHost, Vec<Handles>, Events, tempfile::TempDir) {
    let (host, handles, events, dir) = host_of(&["mod_manager", "nif", "other"]);
    let mut host = host.with_launch(Some(path.into()), resolver);
    host.settings_mut().active_workspace = saved.into();
    for handle in &handles {
        *handle.open_result.borrow_mut() = Some(true);
    }
    (host, handles, events, dir)
}

#[test]
fn first_frame_prefers_launch_target_over_saved_and_does_not_remember() {
    let (mut host, _, events, dir) = launch_host("a.nif", "other");
    host.first_frame_setup();
    assert_eq!(host.active_id(), Some("nif"));
    assert!(events.borrow().iter().any(|e| e.starts_with("nif:open a.nif")));
    assert_eq!(host.settings().active_workspace, "other");
    assert_eq!(settings(&dir).active_workspace, "nif");
}

#[test]
fn first_frame_uses_saved_workspace_then_first() {
    let (mut host, _, _, _dir) = launch_host("readme.txt", "other");
    host.first_frame_setup();
    assert_eq!(host.active_id(), Some("other"));
    let (mut host, _, _, _dir) = launch_host("readme.txt", "missing");
    host.first_frame_setup();
    assert_eq!(host.active_id(), Some("mod_manager"));
}

#[test]
fn launch_open_runs_once() {
    let (mut host, _, events, _dir) = launch_host("a.nif", "nif");
    assert!(host.handle_launch_open());
    assert!(!host.handle_launch_open());
    assert_eq!(events.borrow().iter().filter(|e| e.starts_with("nif:open")).count(), 1);
}

#[test]
fn launch_open_reports_nxm_and_package_failures() {
    let (mut host, handles, _, _dir) = launch_host("nxm://fallout4/mods/1/files/2", "nif");
    *handles[0].open_result.borrow_mut() = None;
    assert!(!host.handle_launch_open());
    assert_eq!(host.launch_error(), Some("Nexus browser request rejected. Paste a fresh valid link in Nexus setup."));

    let (mut host, handles, _, _dir) = launch_host("mod.zip", "nif");
    *handles[0].open_result.borrow_mut() = None;
    assert!(!host.handle_launch_open());
    assert_eq!(host.launch_error(), Some("Package opening failed: rejected"));
}

#[test]
fn launch_open_ignores_unhandled_paths_and_missing_workspaces() {
    let (mut host, _, events, _dir) = launch_host("notes.txt", "nif");
    assert!(!host.handle_launch_open());
    assert!(events.borrow().is_empty());
    let dir = tempfile::tempdir().unwrap();
    let mut host = ToolkitHost::new(settings(&dir), vec![Box::new(Placeholder)]).with_launch(Some("a.nif".into()), resolver);
    assert!(!host.handle_launch_open());
    assert_eq!(host.active_id(), None);
}

#[test]
fn file_drop_goes_to_the_active_workspace_only() {
    let (mut host, _, _, _dir) = host_of(&["droppy", "plain"]);
    assert!(!host.handle_file_drop(&[], [0.0, 0.0]));
    host.switch_workspace("plain", false).unwrap();
    assert!(!host.handle_file_drop(&[], [0.0, 0.0]));
    host.switch_workspace("droppy", false).unwrap();
    assert!(host.handle_file_drop(&[], [0.0, 0.0]));
}

fn quit_host(states: &[Option<u64>]) -> (ToolkitHost, Vec<Handles>, Events, tempfile::TempDir) {
    let names = ["w0", "w1", "w2"];
    let (mut host, handles, events, dir) = host_of(&names[..states.len()]);
    for (handle, state) in handles.iter().zip(states) {
        *handle.state.borrow_mut() = *state;
    }
    host.request_quit();
    (host, handles, events, dir)
}

fn scripted(handles: &[Handles]) -> impl FnMut(&mut dyn Workspace) -> ExitVote + '_ {
    move |workspace| {
        let index: usize = workspace.id()[1..].parse().unwrap();
        let mut votes = handles[index].votes.borrow_mut();
        if votes.is_empty() { ExitVote::Ready } else { votes.remove(0) }
    }
}

#[test]
fn quit_cancel_clears_the_transaction() {
    let (mut host, handles, events, _dir) = quit_host(&[None, None]);
    handles[1].votes.borrow_mut().push(ExitVote::Cancel);
    assert_eq!(host.confirm_quit_with(scripted(&handles)), QuitStatus::Idle);
    assert!(!host.is_quit_pending());
    assert!(count(&events, "w0:reset") >= 1);
    assert_eq!(host.confirm_quit_with(scripted(&handles)), QuitStatus::Idle);
}

#[test]
fn quit_waits_then_exits_without_asking_approved_editors_again() {
    let (mut host, handles, _, _dir) = quit_host(&[Some(1), Some(5)]);
    handles[1].votes.borrow_mut().extend([ExitVote::Waiting, ExitVote::Ready]);
    let asked = RefCell::new(Vec::new());
    let mut vote = |w: &mut dyn Workspace| {
        asked.borrow_mut().push(w.id().to_owned());
        scripted(&handles)(w)
    };
    assert_eq!(host.confirm_quit_with(&mut vote), QuitStatus::Waiting);
    assert_eq!(host.confirm_quit_with(&mut vote), QuitStatus::Exit);
    assert_eq!(*asked.borrow(), ["w0", "w1", "w1"]);
}

#[test]
fn quit_snapshot_change_invalidates_an_approval() {
    let (mut host, handles, events, _dir) = quit_host(&[Some(1), Some(5)]);
    handles[1].votes.borrow_mut().push(ExitVote::Waiting);
    assert_eq!(host.confirm_quit_with(scripted(&handles)), QuitStatus::Waiting);
    *handles[0].state.borrow_mut() = Some(2);
    let before = count(&events, "w0:reset");
    let asked = RefCell::new(Vec::new());
    let status = host.confirm_quit_with(|w| {
        asked.borrow_mut().push(w.id().to_owned());
        ExitVote::Ready
    });
    assert_eq!(status, QuitStatus::Exit);
    assert!(count(&events, "w0:reset") > before, "changed editor is reset");
    assert_eq!(*asked.borrow(), ["w0", "w1"], "changed editor is asked again");
}

#[test]
fn quit_final_validation_catches_a_change_during_the_last_vote() {
    let (mut host, handles, _, _dir) = quit_host(&[Some(1), None]);
    let state = handles[0].state.clone();
    let mut changed = false;
    let status = host.confirm_quit_with(|w| {
        if w.id() == "w1" && !changed {
            changed = true;
            *state.borrow_mut() = Some(99);
        }
        ExitVote::Ready
    });
    assert_eq!(status, QuitStatus::Waiting);
    assert!(host.is_quit_pending());
    assert_eq!(host.confirm_quit_with(|_| ExitVote::Ready), QuitStatus::Exit);
}

#[test]
fn repeated_quit_requests_keep_one_transaction() {
    let (mut host, handles, events, _dir) = quit_host(&[None]);
    handles[0].votes.borrow_mut().push(ExitVote::Waiting);
    assert_eq!(host.confirm_quit_with(scripted(&handles)), QuitStatus::Waiting);
    let resets = count(&events, "w0:reset");
    host.request_quit();
    assert_eq!(count(&events, "w0:reset"), resets, "second request does not reset the prompt");
}

#[test]
fn relaunch_setup_clears_setup_complete_and_rolls_back_on_spawn_error() {
    let (mut host, _, _, dir) = host_of(&["a"]);
    host.settings_mut().setup_complete = true;
    host.relaunch_setup_with(|| Ok(())).unwrap();
    assert!(!settings(&dir).setup_complete);

    host.settings_mut().setup_complete = true;
    let error = host.relaunch_setup_with(|| Err(std::io::Error::other("no exe")));
    assert!(error.is_err());
    assert!(host.settings().setup_complete);
    assert!(settings(&dir).setup_complete);
}

#[test]
fn shutdown_cleans_up_collects_and_saves() {
    let (mut host, _, events, dir) = host_of(&["a", "b"]);
    host.shutdown().unwrap();
    assert_eq!(count(&events, "a:cleanup"), 1);
    assert_eq!(count(&events, "b:cleanup"), 1);
    assert_eq!(settings(&dir).get_workspace_settings("b")["zoom"], 9);
}
