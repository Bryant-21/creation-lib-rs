use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use dear_app::GpuApi;
use dear_app::imgui::{Context, Ui};
use dear_implot::PlotContext;
use dear_node_editor::EditorContext;
use ui_kit::image_inspector::TextureRegistry;
use mk_core::settings::ToolkitSettings;
use serde_json::Value;
use ui_kit::fonts::UiFonts;
use ui_kit::log_panel::LogPanel;
use ui_kit::widgets::semantic_color;

use crate::addons::{Addons, node_editor_context};
use crate::workspace::{Background, ExitVote, InitCx, Workspace, text_editor_factory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitStatus {
    /// No quit pending, or it was cancelled or its exit action failed: keep running.
    Idle,
    Waiting,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitAction {
    None,
    RelaunchSetup,
}

/// `(workspace id, path)` for a startup argument.
pub type LaunchResolver = fn(&str) -> Option<(String, String)>;

const WORKSPACE_ERROR_TITLE: &str = "Viewport##error";
const WORKSPACE_ERROR_TEXT: &str = "Workspace error \u{2014} see Log panel";

pub struct ToolkitHost {
    workspaces: Vec<Box<dyn Workspace>>,
    initialized: Vec<bool>,
    active: Option<usize>,
    settings: ToolkitSettings,
    fonts: Option<UiFonts>,
    log_panel: LogPanel,
    launch_path: Option<String>,
    launch_resolver: LaunchResolver,
    launch_open_done: bool,
    launch_error: Option<String>,
    first_frame: bool,
    quit_pending: bool,
    quit_action: QuitAction,
    quit_approvals: Vec<Option<u64>>,
    quit_waiting: Option<usize>,
}

fn no_launch_target(_: &str) -> Option<(String, String)> {
    None
}

impl ToolkitHost {
    /// `workspaces` in registry order (see `registry::create`).
    pub fn new(mut settings: ToolkitSettings, workspaces: Vec<Box<dyn Workspace>>) -> Self {
        for workspace in &workspaces {
            settings.apply_defaults(workspace.id(), workspace.settings_defaults());
        }
        let count = workspaces.len();
        let mut host = Self {
            workspaces,
            initialized: vec![false; count],
            active: None,
            settings,
            fonts: None,
            log_panel: LogPanel::new("toolkit_log"),
            launch_path: None,
            launch_resolver: no_launch_target,
            launch_open_done: false,
            launch_error: None,
            first_frame: true,
            quit_pending: false,
            quit_action: QuitAction::None,
            quit_approvals: vec![None; count],
            quit_waiting: None,
        };
        host.apply_settings_to_workspaces();
        host
    }

    pub fn with_launch(mut self, path: Option<String>, resolver: LaunchResolver) -> Self {
        self.launch_path = path.filter(|path| !path.is_empty());
        self.launch_resolver = resolver;
        self
    }

    pub fn set_fonts(&mut self, fonts: UiFonts) {
        self.fonts = Some(fonts);
    }

    pub fn settings(&self) -> &ToolkitSettings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut ToolkitSettings {
        &mut self.settings
    }

    pub fn settings_and_active_mut(&mut self) -> (&mut ToolkitSettings, Option<&mut (dyn Workspace + 'static)>) {
        let active = self.active.map(|index| self.workspaces[index].as_mut());
        (&mut self.settings, active)
    }

    pub fn workspaces(&self) -> &[Box<dyn Workspace>] {
        &self.workspaces
    }

    pub fn workspaces_mut(&mut self) -> &mut [Box<dyn Workspace>] {
        &mut self.workspaces
    }

    pub fn has_workspace(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    pub fn active_id(&self) -> Option<&str> {
        self.active.map(|index| self.workspaces[index].id())
    }

    pub fn active_workspace_mut(&mut self) -> Option<&mut (dyn Workspace + 'static)> {
        let index = self.active?;
        Some(self.workspaces[index].as_mut())
    }

    pub fn log_panel(&mut self) -> &mut LogPanel {
        &mut self.log_panel
    }

    /// User-facing message from a failed launch open (nxm or package), for the mod manager to show.
    pub fn launch_error(&self) -> Option<&str> {
        self.launch_error.as_deref()
    }

    pub fn shared_panel_labels(&self) -> Vec<&str> {
        vec!["Log"]
    }

    /// False when no shared panel has that dock label.
    pub fn draw_shared_panel(&mut self, ui: &Ui, label: &str) -> bool {
        if label != "Log" {
            return false;
        }
        self.log_panel.draw(ui);
        true
    }

    pub fn apply_settings_to_workspaces(&mut self) {
        let indexes = Value::Object(self.settings.indexes());
        for workspace in &mut self.workspaces {
            let mut values = self.settings.get_workspace_settings(workspace.id());
            values.insert("indexes".into(), indexes.clone());
            workspace.apply_settings(&values);
        }
    }

    pub fn collect_workspace_settings(&mut self) {
        for workspace in &self.workspaces {
            let mut values = workspace.collect_settings();
            values.remove("indexes");
            self.settings.set_workspace_settings(workspace.id(), values);
        }
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.workspaces.iter().position(|workspace| workspace.id() == id)
    }

    fn ensure_initialized(&mut self, index: usize, gpu: Option<&mut GpuApi<'_>>) -> bool {
        if self.initialized[index] {
            return true;
        }
        let mut cx = InitCx { settings: &self.settings, fonts: self.fonts.as_ref(), gpu };
        match self.workspaces[index].initialize(&mut cx) {
            Ok(()) => {
                self.initialized[index] = true;
                true
            }
            Err(error) => {
                log::error!("Failed to initialize {}: {error:#}", self.workspaces[index].id());
                false
            }
        }
    }

    pub fn switch_workspace(&mut self, id: &str, remember: bool) -> Result<()> {
        self.switch_workspace_with_gpu(id, remember, None)
    }

    /// Workspaces that draw into GPU textures get the `GpuApi` for their lazy first `initialize`.
    pub fn switch_workspace_with_gpu(&mut self, id: &str, remember: bool, gpu: Option<&mut GpuApi<'_>>) -> Result<()> {
        let index = self.position(id).ok_or_else(|| anyhow!("Unknown workspace: {id}"))?;
        if self.active == Some(index) {
            return Ok(());
        }
        if !self.ensure_initialized(index, gpu) {
            return Err(anyhow!("Failed to initialize workspace {id}"));
        }
        if let Some(previous) = self.active {
            self.workspaces[previous].on_deactivate();
        }
        self.active = Some(index);
        self.workspaces[index].on_activate();
        if remember && self.settings.active_workspace != id {
            self.settings.active_workspace = id.to_owned();
            if let Err(error) = self.settings.save() {
                log::error!("Failed to save settings: {error}");
            }
        }
        log::info!("Switched to workspace: {}", self.workspaces[index].name());
        Ok(())
    }

    pub fn handle_launch_open(&mut self) -> bool {
        if std::mem::replace(&mut self.launch_open_done, true) {
            return false;
        }
        let Some(launch) = self.launch_path.clone() else { return false };
        let Some((workspace_id, path)) = (self.launch_resolver)(&launch) else {
            log::info!("No launch handler for path: {launch}");
            return false;
        };
        // A standalone variant without that workspace offers the file to its own, which says whether it opens it.
        let workspace_id = match self.active_id() {
            Some(active) if !self.has_workspace(&workspace_id) => active.to_string(),
            _ => workspace_id,
        };
        if !self.has_workspace(&workspace_id) {
            log::warn!("Launch target workspace not found: {workspace_id}");
            return false;
        }
        if self.switch_workspace(&workspace_id, false).is_err() {
            return false;
        }
        let is_mod_manager = workspace_id == "mod_manager";
        let is_nxm = path.to_lowercase().starts_with("nxm:");
        let index = self.position(&workspace_id).expect("checked above");
        match self.workspaces[index].open_file(path.as_ref()) {
            Ok(false) => {
                log::warn!("Workspace {workspace_id} cannot open files directly");
                false
            }
            Ok(true) => {
                if is_mod_manager {
                    self.launch_path = None;
                    log::info!("{}", if is_nxm { "Received Nexus browser request" } else { "Selected startup mod package for review" });
                } else {
                    log::info!("Opened startup file in {workspace_id} workspace: {path}");
                }
                true
            }
            Err(error) => {
                if is_mod_manager && is_nxm {
                    self.launch_path = None;
                    self.launch_error = Some("Nexus browser request rejected. Paste a fresh valid link in Nexus setup.".into());
                    log::error!("Nexus browser request rejected");
                } else if is_mod_manager {
                    self.launch_path = None;
                    self.launch_error = Some(format!("Package opening failed: {error}"));
                    log::error!("Startup mod package was rejected");
                } else {
                    log::error!("Failed to open startup file: {path}\n{error:#}");
                }
                false
            }
        }
    }

    pub fn sync_settings(&mut self) {
        let mut changed = false;
        for workspace in &mut self.workspaces {
            changed |= workspace.sync_settings(&mut self.settings);
        }
        if changed && let Err(error) = self.settings.save() {
            log::error!("Failed to save settings: {error}");
        }
    }

    /// The last `switch_to` request wins and is not remembered.
    pub fn run_background(&mut self) {
        let mut switch_to = None;
        for (index, workspace) in self.workspaces.iter_mut().enumerate() {
            if self.active == Some(index) {
                continue;
            }
            let mut bg = Background::default();
            workspace.background(&mut bg);
            switch_to = bg.switch_to.or(switch_to);
        }
        if let Some(id) = switch_to
            && let Err(error) = self.switch_workspace(id, false)
        {
            log::error!("{error:#}");
        }
    }

    /// Call once where a `&Context` exists (`configure_imgui`).
    pub fn attach_node_editors(&mut self, mut make: impl FnMut(&str) -> Result<EditorContext>) {
        for workspace in self.workspaces.iter_mut().filter(|w| w.required_addons().contains(Addons::NODE_EDITOR)) {
            match make(workspace.id()) {
                Ok(editor) => workspace.attach_node_editor(editor),
                Err(error) => log::error!("Node editor for {} unavailable: {error:#}", workspace.id()),
            }
        }
    }

    /// Call once in `configure_imgui`, so build the host before the run.
    pub fn attach_addons(&mut self, imgui: &Context, ini_dir: Option<&Path>) {
        for workspace in self.workspaces.iter_mut().filter(|w| w.required_addons().contains(Addons::IMPLOT)) {
            match PlotContext::try_create(imgui) {
                Ok(plot) => workspace.attach_plot_context(plot),
                Err(error) => log::error!("ImPlot for {} unavailable: {error}", workspace.id()),
            }
        }
        self.attach_node_editors(|id| node_editor_context(imgui, ini_dir, id));
        let make = text_editor_factory(imgui);
        for workspace in self.workspaces.iter_mut().filter(|w| w.required_addons().contains(Addons::TEXT_EDITOR)) {
            workspace.attach_text_editors(make.clone());
        }
    }

    pub fn replace_settings(&mut self, mut settings: ToolkitSettings) {
        for workspace in &self.workspaces {
            settings.apply_defaults(workspace.id(), workspace.settings_defaults());
        }
        self.settings = settings;
        self.apply_settings_to_workspaces();
    }

    pub fn pre_frame(&mut self, textures: &mut dyn TextureRegistry) {
        if let Some(workspace) = self.active_workspace_mut() {
            workspace.pre_frame(textures);
        }
    }

    pub fn handle_file_drop(&mut self, paths: &[PathBuf], pos: [f32; 2]) -> bool {
        self.active_workspace_mut().is_some_and(|workspace| workspace.handle_file_drop(paths, pos))
    }

    /// First frame: launch target > saved workspace > first, then the launch open.
    pub fn first_frame_setup(&mut self) {
        self.first_frame = false;
        if self.workspaces.is_empty() {
            return;
        }
        let launch_target = self.launch_path.as_deref().and_then(|path| (self.launch_resolver)(path));
        let remember = launch_target.is_none();
        let mut initial = match &launch_target {
            Some((id, _)) => id.clone(),
            None => self.settings.active_workspace.clone(),
        };
        if !self.has_workspace(&initial) {
            initial = self.workspaces[0].id().to_owned();
        }
        if let Err(error) = self.switch_workspace(&initial, remember) {
            log::error!("{error:#}");
        }
        self.handle_launch_open();
    }

    pub fn draw(&mut self, ui: &Ui) {
        if self.first_frame {
            self.first_frame_setup();
        }
        if !self.draw_active(|workspace| workspace.draw(ui)) {
            ui.window(WORKSPACE_ERROR_TITLE).build(|| {
                ui.text_colored(semantic_color(ui, "error"), WORKSPACE_ERROR_TEXT);
            });
        }
    }

    /// Runs `draw` on the active workspace; an `Err` is logged and returns false.
    pub fn draw_active(&mut self, draw: impl FnOnce(&mut dyn Workspace) -> Result<()>) -> bool {
        let Some(workspace) = self.active_workspace_mut() else { return true };
        match draw(workspace) {
            Ok(()) => true,
            Err(error) => {
                log::error!("Workspace error: {error:#}");
                false
            }
        }
    }

    /// `draw_window_gpu` when the real window has a GPU, `draw_window` on the screenshot path.
    pub fn draw_workspace_window(&mut self, ui: &Ui, label: &str, gpu: Option<&mut GpuApi<'_>>) -> bool {
        self.draw_active(|workspace| match gpu {
            Some(gpu) => workspace.draw_window_gpu(ui, label, gpu),
            None => workspace.draw_window(ui, label),
        })
    }

    pub fn request_quit(&mut self) {
        self.begin_quit(QuitAction::None);
    }

    pub fn request_quit_and_relaunch_setup(&mut self) {
        self.begin_quit(QuitAction::RelaunchSetup);
    }

    /// Repeated requests keep the same prompt.
    fn begin_quit(&mut self, action: QuitAction) {
        if !self.quit_pending {
            self.reset_quit();
            self.quit_pending = true;
            self.quit_action = action;
        }
    }

    pub fn is_quit_pending(&self) -> bool {
        self.quit_pending
    }

    /// Clears only quit UI and approvals; edits and in-flight saves stay.
    pub fn reset_quit(&mut self) {
        self.quit_approvals.iter_mut().for_each(|approval| *approval = None);
        self.quit_waiting = None;
        for workspace in &mut self.workspaces {
            workspace.reset_exit_confirmation();
        }
    }

    pub fn cancel_quit(&mut self) {
        self.quit_pending = false;
        self.quit_action = QuitAction::None;
        self.reset_quit();
    }

    pub fn confirm_quit(&mut self, ui: &Ui) -> QuitStatus {
        self.confirm_quit_with(|workspace| workspace.confirm_exit(ui))
    }

    /// Approvals backed by an `exit_state` snapshot last until that snapshot changes.
    pub fn confirm_quit_with(&mut self, mut vote: impl FnMut(&mut dyn Workspace) -> ExitVote) -> QuitStatus {
        if !self.quit_pending {
            return QuitStatus::Idle;
        }
        let count = self.workspaces.len();
        let mut states: Vec<Option<u64>> = vec![None; count];
        let mut invalidated = false;
        for (index, slot) in states.iter_mut().enumerate() {
            *slot = self.workspaces[index].exit_state();
            if slot.is_none() {
                continue;
            }
            if self.quit_approvals[index].is_some() && self.quit_approvals[index] != *slot {
                self.quit_approvals[index] = None;
                self.workspaces[index].reset_exit_confirmation();
                invalidated = true;
            }
        }
        if invalidated && let Some(waiting) = self.quit_waiting.take() {
            self.workspaces[waiting].reset_exit_confirmation();
        }
        for (index, state) in states.iter().enumerate() {
            if state.is_some() && self.quit_approvals[index] == *state {
                continue;
            }
            match vote(self.workspaces[index].as_mut()) {
                ExitVote::Ready => {
                    if state.is_some() {
                        self.quit_approvals[index] = self.workspaces[index].exit_state();
                    }
                }
                ExitVote::Cancel => {
                    self.cancel_quit();
                    return QuitStatus::Idle;
                }
                ExitVote::Waiting => {
                    self.quit_waiting = Some(index);
                    return QuitStatus::Waiting;
                }
            }
        }
        // A later vote may have finished a job or changed an earlier editor.
        for index in 0..count {
            if self.quit_approvals[index].is_some() && self.quit_approvals[index] != self.workspaces[index].exit_state() {
                self.quit_approvals[index] = None;
                self.workspaces[index].reset_exit_confirmation();
                self.quit_waiting = None;
                return QuitStatus::Waiting;
            }
        }
        let action = std::mem::replace(&mut self.quit_action, QuitAction::None);
        self.quit_pending = false;
        self.reset_quit();
        if action == QuitAction::RelaunchSetup
            && let Err(error) = self.relaunch_setup()
        {
            log::error!("Exit action failed; keeping the application open: {error:#}");
            return QuitStatus::Idle;
        }
        QuitStatus::Exit
    }

    pub fn relaunch_setup(&mut self) -> Result<()> {
        self.relaunch_setup_with(|| std::process::Command::new(std::env::current_exe()?).spawn().map(drop))
    }

    pub fn relaunch_setup_with(&mut self, spawn: impl FnOnce() -> io::Result<()>) -> Result<()> {
        self.settings.setup_complete = false;
        self.settings.save()?;
        if let Err(error) = spawn() {
            self.settings.setup_complete = true;
            self.settings.save()?;
            return Err(error.into());
        }
        Ok(())
    }

    pub fn shutdown(&mut self) -> Result<()> {
        for workspace in &mut self.workspaces {
            workspace.cleanup();
        }
        self.collect_workspace_settings();
        self.settings.save()?;
        Ok(())
    }
}
