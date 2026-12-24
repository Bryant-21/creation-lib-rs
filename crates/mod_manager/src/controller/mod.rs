//! The mod manager controller: owns the open library and everything the UI shows, runs one
//! background operation at a time and applies its result on the UI thread (`poll`).
//!
//! The UI calls `poll` once per frame. Work runs on a worker thread against clones of the
//! library; `complete` runs on the polling thread and may touch the whole controller.

mod capture;
mod categories;
mod conflicts;
mod downloads;
mod filter;
mod import;
mod install;
mod interaction;
mod launch;
mod nexus;
mod inventory;
mod overwrite;
mod owned;
mod prepared;
mod profiles;
mod saves;
mod scoped;
mod state;
mod targets;

pub use categories::CategoryEdit;
pub use filter::Query;
pub use launch::LaunchReview;
pub use interaction::{Drag, DragEntry, DropPlan, Placement, ViewOrder, validate_intake};
pub use overwrite::OverwriteChange;
pub use owned::{FieldReview, GroupReview, NameReview};
pub use prepared::PreparedInstall;
pub use profiles::{Organize, organize};
pub use scoped::{Recent, atomically};
pub use state::*;

use crate::downloads::{DownloadJob, DownloadQueue};
use crate::error::{Error, Result};
use crate::extensions::{self, Registry};
use crate::fs::reject_links;
use crate::host::HostPaths;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::library_view::TargetState;
use crate::metadata_observer::{MetadataObserver, ObserverContext, REVIEW_INVALIDATED};
use crate::mo2_migration::MigrationResult;
use crate::mo2_inspection::ImportPreview;
use crate::nexus::NexusClient;
use crate::nexus_auth::{CredentialStore, Credentials};
use crate::nexus_transport::HttpTransport;
use crate::op::{CancelToken, Checkpoint, NoCheckpoint, Op, Progress};
use crate::update_schedule::{Times, UpdateSchedule};
use crate::{runtime, sessions};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const CANCEL_STATUS: &str = "Cancelling; waiting for the operation to roll back.";

type Completion = Box<dyn FnOnce(&mut Controller) -> Result<()> + Send>;
type SharedProgress = Arc<Mutex<(Option<f64>, String)>>;

struct Job {
    cancel: CancelToken,
    progress: SharedProgress,
    handle: JoinHandle<Result<Completion>>,
}

struct JobProgress(SharedProgress);

impl Progress for JobProgress {
    fn report(&self, fraction: Option<f64>, detail: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = (fraction, detail.into());
    }
}

pub struct Controller {
    pub host: HostPaths,
    pub library: Option<Library>,
    /// What the library reported when it was opened (empty when nothing was recovered).
    pub recovery_report: Vec<RecoveryEntry>,
    pub state: ControllerState,
    /// Injected into every job's `Op`: tests fail an operation at a named phase.
    pub checkpoint: Arc<dyn Checkpoint + Send + Sync>,
    pub extensions: Arc<Registry>,
    pub credentials: Arc<dyn Credentials + Send + Sync>,
    /// Builds the session client for a key; tests substitute a fake transport.
    pub nexus_factory: Arc<dyn Fn(&str) -> Result<NexusClient> + Send + Sync>,
    pub spawn: Arc<launch::Spawn>,
    /// `FILE:SECTION:KEY=VALUE` INI overrides the next launch review applies (window mode etc.).
    pub launch_overrides: Vec<String>,
    pub updates: UpdateSchedule,
    pub observer: MetadataObserver,
    /// Set by the update-check actions just before they submit; the next finished job is then
    /// an update job (failure backs the schedule off).
    pub update_pending: bool,
    launching: bool,
    pub cancel_status: String,
    pub(crate) downloads: Option<crate::download_scheduler::Scheduler>,
    download_events: Receiver<DownloadJob>,
    download_sender: Sender<DownloadJob>,
    job: Option<Job>,
    /// Counts connected clients; the Nexus context compares it to detect a replaced client.
    client_epoch: u64,
    startup_auth_checked: bool,
    /// The install review state the running install job re-checks right before it commits.
    install_watch: Option<(Arc<Mutex<serde_json::Value>>, String)>,
    update_failures: u32,
    context_target: Option<TargetState>,
    conflicts: conflicts::ConflictScan,
    filter: filter::Filter,
    runtime_poll_at: f64,
    epoch: Instant,
    diagnosed: Option<(String, String, JobState)>,
}

fn target_log(job_state: JobState, error: &str, message: &str) {
    match (error.is_empty(), job_state) {
        (false, _) => tracing::error!(target: "toolkit.mod_manager", "{}: {}", job_state.as_str(), message),
        (true, JobState::Cancelled) => {
            tracing::warn!(target: "toolkit.mod_manager", "{}: {}", job_state.as_str(), message)
        }
        _ => tracing::info!(target: "toolkit.mod_manager", "{}: {}", job_state.as_str(), message),
    }
}

impl Controller {
    pub fn new(host: HostPaths) -> Self {
        let (download_sender, download_events) = channel();
        Self {
            host,
            library: None,
            recovery_report: vec![],
            state: ControllerState::default(),
            checkpoint: Arc::new(NoCheckpoint),
            extensions: Arc::new(extensions::builtin_registry()),
            credentials: Arc::new(CredentialStore::default()),
            nexus_factory: Arc::new(|key| NexusClient::new(key, Arc::new(HttpTransport::new()?))),
            spawn: Arc::new(|command| command.spawn()),
            launch_overrides: vec![],
            updates: UpdateSchedule::default(),
            observer: MetadataObserver::new(),
            update_pending: false,
            launching: false,
            cancel_status: CANCEL_STATUS.into(),
            downloads: None,
            download_events,
            download_sender,
            job: None,
            client_epoch: 0,
            startup_auth_checked: false,
            install_watch: None,
            update_failures: 0,
            context_target: None,
            conflicts: conflicts::ConflictScan::new(),
            filter: filter::Filter::default(),
            runtime_poll_at: 0.0,
            epoch: Instant::now(),
            diagnosed: None,
        }
    }

    /// Monotonic seconds since this controller started (the clock of every `due`/`next` field).
    pub fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }

    pub(crate) fn times(&self) -> Times {
        Times {
            wall: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
            mono: self.now(),
        }
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn progress(&self) -> (Option<f64>, String) {
        match &self.job {
            Some(job) => job.progress.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            None => self.state.progress.clone(),
        }
    }

    pub fn observer_error(&self) -> &str {
        &self.observer.error
    }

    /// Where finished transfers report: hand it to `Scheduler::new`.
    pub fn download_observer(&self) -> Arc<crate::downloads::Observer> {
        let sender = Mutex::new(self.download_sender.clone());
        Arc::new(move |job: &DownloadJob| {
            let _ = sender.lock().unwrap_or_else(PoisonError::into_inner).send(job.clone());
        })
    }

    pub fn downloads_active(&self) -> bool {
        self.downloads.as_ref().is_some_and(|d| d.active())
    }

    pub fn assert_transfer_idle(&self) -> Result<()> {
        if self.downloads_active() {
            return Err(Error::invalid(
                "Pause background downloads and wait for their checkpoints before changing the library, account, transfer limit or launching a runtime.",
            ));
        }
        Ok(())
    }

    /// `submit` for a launch: a failure also stays in `launch_error` until the next one.
    fn submit_launch<T: Send + 'static>(
        &mut self,
        label: &str,
        work: impl FnOnce(&Op) -> Result<T> + Send + 'static,
        complete: impl FnOnce(&mut Controller, T) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.submit(label, true, work, complete)?;
        self.state.launch_error.clear();
        self.launching = true;
        Ok(())
    }

    /// Starts `work` on the worker thread. `complete` runs on the polling thread with its result.
    pub fn submit<T: Send + 'static>(
        &mut self,
        label: &str,
        allow_runtime: bool,
        work: impl FnOnce(&Op) -> Result<T> + Send + 'static,
        complete: impl FnOnce(&mut Controller, T) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        if self.busy() {
            return Err(Error::invalid("Wait for the current operation to finish."));
        }
        if self.runtime_active() && !allow_runtime {
            return Err(Error::invalid(
                "Close the running native runtime before changing this library or starting another operation.",
            ));
        }
        self.state.error.clear();
        self.state.status = label.into();
        self.state.progress = (None, String::new());
        self.state.job_state = JobState::Running;
        self.cancel_status = CANCEL_STATUS.into();
        let cancel = CancelToken::new();
        let progress = SharedProgress::default();
        let checkpoint = self.checkpoint.clone();
        let (worker_cancel, worker_progress) = (cancel.clone(), progress.clone());
        let handle = std::thread::Builder::new()
            .name("mod-manager".into())
            .spawn(move || {
                let reporter = JobProgress(worker_progress);
                let op = Op {
                    cancel: &worker_cancel,
                    progress: &reporter,
                    checkpoint: &*checkpoint,
                };
                let value = work(&op)?;
                Ok(Box::new(move |controller: &mut Controller| complete(controller, value)) as Completion)
            })?;
        self.job = Some(Job { cancel, progress, handle });
        self.emit_diagnostics();
        Ok(())
    }

    pub fn cancel(&mut self) {
        let Some(job) = &self.job else { return };
        job.cancel.cancel();
        self.state.status = self.cancel_status.clone();
        self.emit_diagnostics();
    }

    /// Deduplicated on `(status, error, job_state)`; the log panel subscribes to the
    /// `toolkit.mod_manager` target.
    pub fn emit_diagnostics(&mut self) {
        let state = &self.state;
        let key = (state.status.clone(), state.error.clone(), state.job_state);
        if self.diagnosed.as_ref() == Some(&key) {
            return;
        }
        let message = if state.error.is_empty() { &state.status } else { &state.error };
        if !message.is_empty() {
            target_log(state.job_state, &state.error, message);
        }
        self.diagnosed = Some(key);
    }

    pub fn poll(&mut self) -> Result<()> {
        self.emit_diagnostics();
        self.poll_runtime()?;
        self.poll_conflicts();
        self.poll_observer();
        while let Ok(event) = self.download_events.try_recv() {
            let jobs = &mut self.state.nexus.download_jobs;
            match jobs.iter_mut().find(|job| job.id == event.id) {
                Some(slot) => *slot = event,
                None => jobs.insert(0, event),
            }
        }
        self.poll_downloads()?;
        if let Some(job) = &self.job {
            self.state.progress = job.progress.lock().unwrap_or_else(PoisonError::into_inner).clone();
        }
        if let Some((watch, root)) = &self.install_watch {
            *watch.lock().unwrap_or_else(PoisonError::into_inner) = self.install_review_state(root);
        }
        if self.job.as_ref().is_some_and(|job| job.handle.is_finished()) {
            self.install_watch = None;
            self.finish_job()?;
        }
        self.emit_diagnostics();
        Ok(())
    }

    fn finish_job(&mut self) -> Result<()> {
        let job = self.job.take().expect("finished job");
        let update = std::mem::take(&mut self.update_pending);
        let launching = std::mem::take(&mut self.launching);
        self.state.progress = job.progress.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let outcome = job
            .handle
            .join()
            .unwrap_or_else(|_| Err(Error::invalid("The background operation stopped unexpectedly.")));
        match outcome.and_then(|complete| complete(self)) {
            Ok(()) if self.job.is_some() => {}
            Ok(()) => self.state.job_state = JobState::Completed,
            Err(Error::Committed(record)) => {
                let state = &mut self.state;
                state.job_state = JobState::Committed;
                state.status = "Change committed; reopening the library will complete recovery.".into();
                state.error = record.message().into();
                state.reviews.lifecycle_review = None;
                state.reviews.restore_preview = None;
                state.reviews.migration_review = None;
                self.discard_install()?;
                if record.kind != "backup-prune" {
                    self.state.selected_id = if record.kind != "uninstall" { record.mod_id } else { String::new() };
                }
                match self.refresh() {
                    Ok(()) => {}
                    Err(Error::Io(_) | Error::Invalid(_)) => {
                        self.state.error += " Metadata refresh also requires reopening the library.";
                    }
                    Err(error) if error.is_cancelled() => {
                        self.state.error += " Metadata refresh also requires reopening the library.";
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) if error.is_cancelled() => {
                let message = error.to_string();
                self.state.status = message.clone();
                self.state.job_state = JobState::Cancelled;
                match error {
                    Error::Mo2MigrationStopped { result, .. } => {
                        self.accept_migration(&result)?;
                        self.state.status = message;
                    }
                    Error::MigrationCancelled { .. } => {
                        self.state.reviews.migration_review = None;
                        self.refresh()?;
                    }
                    Error::DownloadPaused => self.reload_download_jobs()?,
                    _ => {}
                }
            }
            Err(error) => {
                self.state.error = error.to_string();
                if launching {
                    self.state.launch_error = self.state.error.clone();
                }
                self.state.status = "Operation failed; review the error below.".into();
                self.state.job_state = JobState::Failed;
                let retry = error.retry_after().unwrap_or(3600.0);
                match &error {
                    Error::MigrationInterrupted { .. } => {
                        self.state.reviews.migration_review = None;
                        self.refresh()?;
                    }
                    Error::Mo2MigrationFailed { result, .. } => self.accept_migration(result)?,
                    Error::DownloadFailed(_) => self.reload_download_jobs()?,
                    _ => {}
                }
                if update {
                    self.update_failures += 1;
                    let backoff = retry.max(
                        (3600.0 * 2f64.powi(self.update_failures.min(5) as i32)).min(86400.0),
                    );
                    let times = self.times();
                    let next = times.mono + backoff;
                    self.updates.next_update = next;
                    self.updates.rate_blocked_until = next;
                    self.updates.failed(self.library.as_ref(), backoff, times)?;
                }
            }
        }
        Ok(())
    }

    fn reload_download_jobs(&mut self) -> Result<()> {
        if let Some(library) = &self.library {
            self.state.nexus.download_jobs = DownloadQueue::new(library).records()?;
        }
        Ok(())
    }

    fn poll_observer(&mut self) {
        let paths: Option<Vec<String>> = self
            .state
            .reviews
            .source_metadata_review
            .as_ref()
            .map(|review| review.inputs.iter().map(|input| input.0.clone()).collect());
        let context = ObserverContext {
            library: self.library.as_ref(),
            busy: self.job.is_some(),
            runtime_active: self.runtime_active(),
            selected_id: &self.state.selected_id,
            review_paths: paths.as_deref(),
            now: self.epoch.elapsed().as_secs_f64(),
        };
        let polled = self.observer.poll(&context);
        if polled.review_invalidated {
            self.state.reviews.source_metadata_review = None;
            self.state.status = REVIEW_INVALIDATED.into();
        }
        if polled.changed {
            self.filter.reset();
        }
    }

    /// Re-reads the running sessions at most every 0.3 s.
    fn poll_runtime(&mut self) -> Result<()> {
        let Some(library) = &self.library else { return Ok(()) };
        let now = self.now();
        if now < self.runtime_poll_at {
            return Ok(());
        }
        self.runtime_poll_at = now + 0.3;
        let sessions = sessions::active_sessions(library.root())?;
        let runtime = &mut self.state.runtime;
        if let Some((path, status)) = sessions.last() {
            runtime.runtime_session = Some(path.clone());
            runtime.runtime_status = status.clone();
            if sessions.iter().any(|(_, s)| s["state"] == "identity-unverified") {
                self.state.error =
                    "Runtime identity could not be verified; library changes remain locked.".into();
            }
        } else if let Some(session) = runtime.runtime_session.clone() {
            let mut status = runtime::session_status(&session)?;
            if is_active_state(&status) {
                status["state"] = json!("interrupted");
            }
            runtime.runtime_status = status;
        }
        runtime.runtime_sessions = sessions;
        Ok(())
    }

    fn poll_downloads(&mut self) -> Result<()> {
        let Some(scheduler) = &self.downloads else { return Ok(()) };
        let outcomes = scheduler.poll();
        for outcome in &outcomes {
            match outcome.state {
                "complete" => {
                    self.state.nexus.pending_links.remove(&outcome.identity);
                    self.state.status =
                        "Background archive ready. Review it with Install before adding it to a profile.".into();
                }
                "failed" => self.state.error = outcome.detail.clone(),
                _ => self.state.status = outcome.detail.clone(),
            }
        }
        if !outcomes.is_empty()
            && let Some(library) = &self.library
        {
            self.state.nexus.download_records = library.downloads()?;
            self.state.nexus.download_jobs = DownloadQueue::new(library).records()?;
        }
        Ok(())
    }

    /// Makes a finished MO2 migration (complete, stopped or failed) the open state.
    pub(crate) fn accept_migration(&mut self, result: &MigrationResult) -> Result<()> {
        self.state.reviews.instance_migration = Some(result.clone());
        if let Some(preview) = &result.preview {
            self.state.reviews.import_preview = Some(preview.clone());
        }
        let Some(library) = &result.library else { return Ok(()) };
        self.discard_install()?;
        self.library = Some(library.clone());
        self.context_target = None;
        let (name, ids): (&str, Vec<&str>) = match &result.preview {
            Some(preview) => (
                preview.configuration["game"]["selected_profile"].as_str().unwrap_or(""),
                preview.profiles.iter().map(|p| p.id.as_str()).collect(),
            ),
            None => ("", vec![]),
        };
        let mut selected = String::new();
        let mut matched = false;
        for profile in library.profiles()? {
            if ids.contains(&profile.id.as_str()) {
                if selected.is_empty() {
                    selected = profile.id.clone();
                }
                if !matched && profile.name == name {
                    selected = profile.id;
                    matched = true;
                }
            }
        }
        self.state.profile_id = selected;
        self.state.reviews.export_preview = None;
        self.refresh()
    }

    /// `locations.library_path`: blank means the open library, else the default one.
    pub fn resolve_destination(&self, path: &str) -> Result<PathBuf> {
        Ok(self
            .host
            .library_path(path, self.library.as_ref().map(Library::root))?)
    }

    /// A destination must not overlap the MO2 instance, its mod/profile folders, mapped sources
    /// or the game folder; nothing is created before this passes.
    pub fn validate_destination(destination: &Path, preview: Option<&ImportPreview>) -> Result<()> {
        reject_links(destination)?;
        let Some(preview) = preview else { return Ok(()) };
        let config = &preview.configuration;
        let mut protected = vec![
            preview.root.clone(),
            preview.mods_root.clone(),
            preview.profiles_root.clone(),
        ];
        if let Some(mapping) = config["source_mappings"].as_object() {
            protected.extend(mapping.values().filter_map(|v| v.as_str()).map(str::to_owned));
        }
        for source in [&config["paths"]["overwrite_directory"], &config["game"]["gamepath"]] {
            if let Some(source) = source.as_str().filter(|s| !s.is_empty()) {
                protected.push(source.into());
            }
        }
        let target = interaction::resolved(&destination.to_string_lossy());
        for source in protected {
            let source = interaction::resolved(&source);
            if interaction::within(&target, &source) || interaction::within(&source, &target) {
                return Err(Error::invalid(
                    "Choose a destination library outside the MO2 instance, mod/profile folders, and game folder. No destination files were created.",
                ));
            }
        }
        Ok(())
    }

    pub fn prepare_library(destination: &Path, create: bool) -> Result<(Library, Vec<RecoveryEntry>)> {
        Library::open(destination, create).map_err(|error| match error {
            Error::Io(_) | Error::Invalid(_) | Error::Database(_) => Error::invalid(format!(
                "Could not prepare import destination '{}': {error}. Check the location, permissions and available disk space, or choose another destination. Existing files were not adopted.",
                destination.display()
            )),
            other => other,
        })
    }

    pub fn open_library(&mut self, path: &str, create: bool) -> Result<()> {
        self.assert_transfer_idle()?;
        let destination = self.resolve_destination(path)?;
        Self::validate_destination(&destination, self.state.reviews.import_preview.as_ref())?;
        self.discard_install()?;
        self.submit(
            "Opening library",
            false,
            move |_| Self::prepare_library(&destination, create),
            |controller, (library, report)| {
                controller.downloads.take().inspect(|d| d.close());
                controller.library = Some(library);
                controller.context_target = None;
                controller.state.profile_id.clear();
                controller.state.reviews.export_preview = None;
                controller.refresh()?;
                controller.state.status = if report.is_empty() {
                    "Library ready. Import MO2 profiles or create a profile to install mods."
                } else {
                    "Library recovered interrupted transactions. Review the Recovery tab."
                }
                .into();
                controller.recovery_report = report;
                Ok(())
            },
        )
    }

    /// Cancels and waits for everything in flight; the controller stays usable afterwards.
    pub fn cleanup(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
        }
        self.observer.close();
        self.conflicts.close();
        if let Some(scheduler) = self.downloads.take() {
            scheduler.close();
        }
        if let Some(job) = self.job.take() {
            let _ = job.handle.join();
        }
        let _ = self.discard_install();
        if let Some(client) = &mut self.state.nexus.nexus_client {
            client.forget();
        }
        self.state.nexus.pending_links.clear();
        self.state.nexus.pending_destinations.clear();
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.cleanup();
    }
}
