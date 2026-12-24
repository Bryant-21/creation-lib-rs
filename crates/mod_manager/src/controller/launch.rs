use super::Controller;
use crate::agent::{apply_launch_settings, parse_override};
use crate::error::{Error, Result};
use crate::executable_catalog;
use crate::executables::{self, Executable, LaunchPlan};
use crate::launch_resolution::{self, Resolution};
use crate::library_runtime::Library;
use crate::native_builder::Builder;
use crate::library_view::TargetState;
use crate::op::Op;
use crate::plugin_inventory::Scope;
use crate::plugin_state::profile_game;
use crate::runtime::{self, RuntimePlan, StartOptions};
use crate::runtime_plan::{self, PrepareOptions};
use crate::sessions;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Child, Command};

/// Starts a reviewed direct launch; tests substitute a harmless process.
pub type Spawn = dyn Fn(&mut Command) -> std::io::Result<Child> + Send + Sync;

/// What `prepare_launch` reviewed: a plain process, or a virtualized runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchReview {
    Direct(Box<LaunchPlan>),
    Runtime(Box<RuntimePlan>),
}

impl Controller {
    fn require_idle_library(&self, message: &str) -> Result<crate::library_runtime::Library> {
        match &self.library {
            Some(library) if !self.busy() && !self.runtime_active() => Ok(library.clone()),
            _ => Err(Error::invalid(message)),
        }
    }

    pub fn save_executable(&mut self, executable: Executable) -> Result<Executable> {
        let library = self.require_idle_library(
            "Open a library and finish the current operation/runtime before editing executables.",
        )?;
        let saved = library.save_executable(&executable)?;
        self.refresh()?;
        self.state.status = "Executable saved locally; its MO2 definition stays unchanged.".into();
        Ok(saved)
    }

    pub fn remove_executable(&mut self, identifier: &str) -> Result<()> {
        let library =
            self.require_idle_library("Finish the current operation/runtime before removing an executable.")?;
        library.remove_executable(identifier)?;
        self.refresh()?;
        self.state.status = "Executable removed locally; repeat import will keep it removed.".into();
        Ok(())
    }

    pub fn save_executables(
        &mut self,
        instance: &str,
        expected: &str,
        items: &[Executable],
        default: &str,
    ) -> Result<Vec<Executable>> {
        let library =
            self.require_idle_library("Finish the current worker/runtime before editing executables.")?;
        let saved = executable_catalog::save(&library, instance, expected, items, default, &Op::none())?;
        self.refresh()?;
        self.state.status = "Executable definitions, order and default saved locally.".into();
        Ok(saved)
    }

    fn review_request(&self, executable_id: &str) -> Result<ReviewRequest> {
        let mut executable = self.state.executables.iter().find(|e| e.id == executable_id).cloned();
        if !self.state.target_id.is_empty()
            && let Some(target) = self.state.target_executable.as_ref().filter(|e| e.id == executable_id)
        {
            executable = Some(target.clone());
        }
        let Some(executable) = executable else {
            return Err(Error::invalid("Select a configured executable first."));
        };
        let profile = self.state.profiles.iter().find(|profile| profile.id == self.state.profile_id);
        let profile_name = profile.map(|profile| profile.name.clone()).unwrap_or_default();
        let profile_files = profile.map(|profile| profile.files.clone()).unwrap_or_default();
        Ok(ReviewRequest {
            executable,
            profile_name,
            profile_id: self.state.profile_id.clone(),
            selected_target: self.state.target_id.clone(),
            instance_game: self.state.instance_configuration["game"]["gamepath"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
            builder: self.host.native_builder(),
            library: self.library.clone(),
            profile_files,
            overrides: self.launch_overrides.clone(),
        })
    }

    /// Switches to the installation a review resolved; returns the status suffix naming it.
    fn accept_resolution(&mut self, resolution: Option<Resolution>) -> Result<String> {
        let Some(resolution) = resolution else {
            return Ok(String::new());
        };
        self.discard_install()?;
        self.state.target_id = resolution.target_id;
        self.context_target = None;
        self.state.reviews.target_review = None;
        self.refresh()?;
        Ok(format!(" Using the selected executable's installation: {}", resolution.game_root))
    }

    fn accept_started(&mut self, started: StartedInfo, review: LaunchReview) -> Result<()> {
        self.state.reviews.launch_review = None;
        match (started, review) {
            (Some((session, process, status)), LaunchReview::Runtime(plan)) => {
                let runtime = &mut self.state.runtime;
                runtime.runtime_session = Some(session);
                runtime.runtime_process = Some(process);
                runtime.runtime_status = status;
                if let Some(library) = &self.library {
                    self.state.runtime.runtime_sessions = sessions::active_sessions(library.root())?;
                }
                self.state.status = format!(
                    "Project filespace runtime {}: {} | {}",
                    self.state.runtime.runtime_status["state"].as_str().unwrap_or(""),
                    plan.launch.executable.title,
                    plan.launch.profile_name
                );
            }
            (_, LaunchReview::Direct(plan)) => {
                self.state.status = format!(
                    "Started {} directly. The selected mod profile is not virtualized.",
                    plan.executable.title
                );
            }
            (None, LaunchReview::Runtime(_)) => unreachable!("a runtime launch reports its session"),
        }
        Ok(())
    }

    pub fn prepare_launch(&mut self, executable_id: &str) -> Result<()> {
        let request = self.review_request(executable_id)?;
        self.state.reviews.launch_review = None;
        self.submit_launch(
            "Reviewing executable launch",
            move |op| request.run(false, op),
            |controller, (review, resolution, _)| {
                let status = "Launch ready for review.".to_owned() + &controller.accept_resolution(resolution)?;
                controller.state.reviews.launch_review = Some(review?);
                controller.state.status = status;
                Ok(())
            },
        )
    }

    pub fn start_launch(
        &mut self,
        accept_minimal_ini: bool,
        accept_experimental: bool,
        disable_mcp: bool,
    ) -> Result<()> {
        self.assert_transfer_idle()?;
        let Some(review) = self.state.reviews.launch_review.clone() else {
            return Err(Error::invalid("Review the executable before running it."));
        };
        let captured = self.capture();
        let builder = self.host.native_builder();
        let spawn = self.spawn.clone();
        let worker_review = review.clone();
        self.submit_launch(
            "Starting reviewed executable",
            move |op| {
                let options = StartOptions {
                    accept_minimal_ini,
                    accept_experimental,
                    builder: Some(&builder),
                    ..StartOptions::default()
                };
                let scope = captured.as_ref().map(|captured| captured.scope());
                start_reviewed(worker_review, scope.as_ref(), &options, disable_mcp, &*spawn, op)
            },
            move |controller, started| controller.accept_started(started, review),
        )
    }

    /// Reviews and starts in one job without the review screen: missing INIs get minimal local
    /// settings and incompatible F4SE plugins become warnings instead of blocking.
    pub fn fast_launch(&mut self, executable_id: &str, disable_mcp: bool) -> Result<()> {
        self.assert_transfer_idle()?;
        let request = self.review_request(executable_id)?;
        self.state.reviews.launch_review = None;
        let spawn = self.spawn.clone();
        self.submit_launch(
            "Launching",
            move |op| {
                let (review, resolution, state) = request.run(true, op)?;
                let started = review.and_then(|review| {
                    if let LaunchReview::Runtime(plan) = &review
                        && plan.experimental
                    {
                        return Err(Error::invalid(
                            "This launch needs the experimental managed F4SE route; turn Fast launch off to review and accept it.",
                        ));
                    }
                    let scope = request.library.as_ref().map(|library| scope_of(library, state));
                    let options = StartOptions {
                        accept_minimal_ini: true,
                        builder: Some(&request.builder),
                        ..StartOptions::default()
                    };
                    let started = start_reviewed(review.clone(), scope.as_ref(), &options, disable_mcp, &*spawn, op)?;
                    Ok((review, started))
                });
                Ok((started, resolution))
            },
            |controller, (started, resolution)| {
                let suffix = controller.accept_resolution(resolution)?;
                let (review, started) = started?;
                let warnings: Vec<String> = match &review {
                    LaunchReview::Runtime(plan) => plan
                        .compatibility
                        .iter()
                        .filter_map(|finding| finding.strip_prefix("Warning: ").map(str::to_owned))
                        .collect(),
                    LaunchReview::Direct(_) => Vec::new(),
                };
                controller.accept_started(started, review)?;
                controller.state.status.push_str(&suffix);
                if !warnings.is_empty() {
                    controller.state.status.push_str(&format!(" | Warnings: {}", warnings.join(" ")));
                }
                Ok(())
            },
        )
    }
}

/// What a review job hands back: the review, the installation it resolved, and that target.
/// A failed review still names its installation, so the UI shows the mods and plugins it checked.
type Reviewed = (Result<LaunchReview>, Option<Resolution>, Option<TargetState>);

/// `(session, process, status)` of a started runtime; `None` for a direct launch.
type StartedInfo = Option<(PathBuf, Value, Value)>;

struct ReviewRequest {
    executable: Executable,
    profile_name: String,
    profile_id: String,
    selected_target: String,
    instance_game: String,
    builder: Builder,
    library: Option<Library>,
    profile_files: Value,
    overrides: Vec<String>,
}

impl ReviewRequest {
    fn run(&self, lenient_plugins: bool, op: &Op) -> Result<Reviewed> {
        if self.executable.mode == "direct" {
            let plan = executables::review(self.executable.clone(), &self.profile_id, &self.profile_name)?;
            return Ok((Ok(LaunchReview::Direct(Box::new(plan))), None, None));
        }
        let library = self.library.as_ref().ok_or_else(|| Error::invalid("Open a library first."))?;
        // Launch targets stage F4SE for Fallout 4 installs; Starfield runs from its instance install.
        let resolution = if profile_game(&self.profile_files) == Some("starfield") {
            Resolution {
                target_id: String::new(),
                game_root: self.instance_game.clone(),
                executable: self.executable.clone(),
            }
        } else {
            launch_resolution::resolve(library, &self.executable, &self.selected_target, &self.instance_game, op)?
        };
        let state = if resolution.target_id.is_empty() {
            None
        } else {
            Some(library.db(|db| TargetState::open(db.conn(), library, &resolution.target_id))?)
        };
        let review = (|| -> Result<LaunchReview> {
            let scope = scope_of(library, state.clone());
            let options = PrepareOptions {
                builder: Some(&self.builder),
                lenient_plugins,
                ..PrepareOptions::default()
            };
            let plan = runtime_plan::prepare(
                &scope,
                &self.profile_id,
                &resolution.executable,
                &resolution.game_root,
                &options,
                op,
            )?;
            let specs = self.overrides.iter().map(|spec| parse_override(spec)).collect::<Result<Vec<_>>>()?;
            let plan = if specs.is_empty() {
                plan
            } else {
                apply_launch_settings(library, &plan, &self.profile_files, &specs, "auto")?.plan
            };
            Ok(LaunchReview::Runtime(Box::new(plan)))
        })();
        Ok((review, Some(resolution), state))
    }
}

fn scope_of(library: &Library, state: Option<TargetState>) -> Scope<'_> {
    match state {
        Some(state) => Scope::targeted(library, state),
        None => Scope::plain(library),
    }
}

fn start_reviewed(
    review: LaunchReview,
    scope: Option<&Scope<'_>>,
    options: &StartOptions<'_>,
    disable_mcp: bool,
    spawn: &Spawn,
    op: &Op,
) -> Result<StartedInfo> {
    op.check()?;
    match review {
        LaunchReview::Runtime(mut plan) => {
            let scope = scope.ok_or_else(|| Error::invalid("Open a library first."))?;
            plan.disable_mcp = disable_mcp;
            let started = runtime::start(scope, &plan, options, op)?;
            Ok(Some((started.session, json!({ "pid": started.process.id() }), started.status)))
        }
        LaunchReview::Direct(plan) => {
            executables::start(&plan, spawn, disable_mcp)?;
            Ok(None)
        }
    }
}
