//! The background provider scan: one scan at a time,
//! restarted from scratch whenever the rows change, partial results published as they appear.

use super::Controller;
use crate::combined_data;
use crate::error::{Error, Result};
use crate::op::{CancelToken, NoCheckpoint, Op};
use crate::plugin_inventory::Scope;
use crate::status::{self, Inspected, StatusIndex};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

type Scanned = (StatusIndex, Option<combined_data::Index>);

enum Event {
    Progress(u64, Option<f64>, String),
    Partial(u64, StatusIndex),
}

pub(super) struct ConflictScan {
    pub(super) generation: u64,
    running_generation: u64,
    due: f64,
    cancel: CancelToken,
    worker: Option<JoinHandle<Result<Scanned>>>,
    events: Receiver<Event>,
    sender: Sender<Event>,
}

impl ConflictScan {
    pub(super) fn new() -> Self {
        let (sender, events) = channel();
        Self {
            generation: 0,
            running_generation: 0,
            due: f64::INFINITY,
            cancel: CancelToken::new(),
            worker: None,
            events,
            sender,
        }
    }

    /// Cancels the running scan and waits for it.
    pub(super) fn close(&mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Controller {
    /// The summarized scan when it still describes the rows, else the loose index alone.
    pub fn conflict_index(&self) -> Option<Inspected<'_>> {
        let state = &self.state;
        if let (Some(status), Some(files)) = (&state.conflict_index, &state.indexes.file_index)
            && Arc::ptr_eq(&status.loose, files)
            && state.conflict_rows == state.rows_revision
        {
            return Some(Inspected::Status(status));
        }
        state.indexes.file_index.as_deref().map(Inspected::Loose)
    }

    /// Drops every scan result and schedules a fresh scan after `delay` seconds.
    pub fn refresh_conflicts(&mut self, delay: f64) {
        self.conflicts.cancel.cancel();
        self.conflicts.generation += 1;
        let ready = self.library.is_some() && !self.state.profile_id.is_empty();
        let now = self.now();
        let state = &mut self.state;
        state.conflict_index = None;
        state.conflict_revision += 1;
        let indexes = &mut state.indexes;
        indexes.file_index = None;
        indexes.archive_index = None;
        indexes.combined_index = None;
        indexes.conflict_scan_error.clear();
        indexes.conflict_scan_progress = (None, "Waiting for local provider scan".into());
        indexes.conflict_scan_state = if ready { "queued" } else { "idle" }.into();
        self.conflicts.due = if ready { now + delay } else { f64::INFINITY };
    }

    fn accept_conflicts(
        &mut self,
        generation: u64,
        status: StatusIndex,
        combined: Option<combined_data::Index>,
        last: bool,
    ) {
        if generation != self.conflicts.generation {
            return;
        }
        if !status::local_matches(&status, &self.state.rows) {
            self.refresh_conflicts(0.15);
            return;
        }
        let now = self.now();
        let state = &mut self.state;
        state.indexes.file_index = Some(status.loose.clone());
        state.conflict_rows = state.rows_revision;
        if let Some(combined) = combined {
            state.indexes.archive_index = Some(combined.archives.clone());
            state.indexes.combined_index = Some(Arc::new(combined));
        }
        if last {
            state.indexes.conflict_scan_state =
                if status.partial { "partial" } else { "ready" }.into();
            state.indexes.conflict_scan_error = status.issues.join("\n");
            self.conflicts.due = now + 60.0;
        }
        state.conflict_index = Some(Arc::new(status));
        state.conflict_revision += 1;
        self.filter.reset();
    }

    pub(super) fn poll_conflicts(&mut self) {
        while let Ok(event) = self.conflicts.events.try_recv() {
            match event {
                Event::Progress(generation, fraction, detail) => {
                    if generation == self.conflicts.generation {
                        self.state.indexes.conflict_scan_progress = (fraction, detail);
                    }
                }
                Event::Partial(generation, status) => {
                    self.accept_conflicts(generation, status, None, false)
                }
            }
        }
        if self.conflicts.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let generation = self.conflicts.running_generation;
            let outcome = self
                .conflicts
                .worker
                .take()
                .expect("finished worker")
                .join()
                .unwrap_or_else(|_| Err(Error::invalid("Local provider scan stopped unexpectedly.")));
            match outcome {
                Ok((status, combined)) => self.accept_conflicts(generation, status, combined, true),
                Err(error) if error.is_cancelled() => {}
                Err(error) => {
                    if generation == self.conflicts.generation {
                        let now = self.now();
                        self.state.indexes.conflict_scan_state = "error".into();
                        self.state.indexes.conflict_scan_error = error.to_string();
                        self.conflicts.due = now + 60.0;
                    }
                }
            }
        }
        let now = self.now();
        let Some(library) = self.library.clone() else { return };
        if self.conflicts.worker.is_some()
            || self.state.profile_id.is_empty()
            || now < self.conflicts.due
            || self.runtime_active()
            || self.busy()
        {
            return;
        }
        let generation = self.conflicts.generation;
        let target = self.scope().and_then(|scope| scope.target.clone());
        let profile = self.state.profile_id.clone();
        let registry = self.extensions.clone();
        let sender = self.conflicts.sender.clone();
        self.conflicts.cancel = CancelToken::new();
        let cancel = self.conflicts.cancel.clone();
        self.conflicts.running_generation = generation;
        self.conflicts.due = f64::INFINITY;
        self.state.indexes.conflict_scan_state = "scanning".into();
        self.conflicts.worker = Some(std::thread::Builder::new()
            .name("local-conflicts".into())
            .spawn(move || {
                let scope = match target {
                    Some(target) => Scope::targeted(&library, target),
                    None => Scope::plain(&library),
                };
                let progress_sender = sender.clone();
                let progress = move |fraction: Option<f64>, detail: &str| {
                    let _ = progress_sender.send(Event::Progress(generation, fraction, detail.into()));
                };
                let op = Op {
                    cancel: &cancel,
                    progress: &progress,
                    checkpoint: &NoCheckpoint,
                };
                let publish = |status: &StatusIndex| {
                    let _ = sender.send(Event::Partial(generation, status.clone()));
                };
                let resolve = |path: &str, loose: Option<&_>, archives: &[_], settings: &_, game: &str| {
                    registry.resolve_archive(path, loose, archives, settings, game)
                };
                status::scan(&scope, &profile, &op, &publish, None, Some(&resolve))
            })
            .expect("spawn conflict scan"));
    }
}
