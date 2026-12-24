//! Parallel owned transfers: persisted queue entries first, then up to `slots` streams.

use crate::download_transfer::TransferSource;
use crate::downloads::{DownloadQueue, Observer};
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::nexus::{NexusClient, NxmLink, nexus_error};
use crate::nexus_transport::{NexusRequest, NexusResponse};
use crate::op::{CancelToken, NoCheckpoint, Op};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub type Identity = (String, u64, u64);

const TRANSFER_LIMIT: usize = 100;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Task = Box<dyn FnOnce() + Send>;

/// Fixed-size worker pool; `shutdown` runs every already submitted task before returning.
struct Pool {
    sender: Mutex<Option<Sender<Task>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Pool {
    fn new(count: usize, name: &str) -> Self {
        let (sender, receiver) = channel::<Task>();
        let receiver: Arc<Mutex<Receiver<Task>>> = Arc::new(Mutex::new(receiver));
        let workers = (0..count)
            .map(|_| {
                let receiver = receiver.clone();
                std::thread::Builder::new()
                    .name(name.into())
                    .spawn(move || {
                        // The receiver guard must drop before the task runs or workers serialize.
                        loop {
                            let next = lock(&receiver).recv();
                            match next {
                                Ok(task) => task(),
                                Err(_) => break,
                            }
                        }
                    })
                    .expect("spawn download worker")
            })
            .collect();
        Self {
            sender: Mutex::new(Some(sender)),
            workers: Mutex::new(workers),
        }
    }

    fn submit(&self, task: Task) -> Result<()> {
        lock(&self.sender)
            .as_ref()
            .and_then(|sender| sender.send(task).ok())
            .ok_or_else(|| Error::invalid("The transfer queue is closed."))
    }

    fn shutdown(&self) {
        lock(&self.sender).take();
        for worker in lock(&self.workers).drain(..) {
            let _ = worker.join();
        }
    }
}

enum Slot {
    Pending,
    Done(Result<PathBuf>),
    Taken,
}

/// One requested file. `identifier` is empty until its queue entry exists.
pub struct Transfer {
    pub identity: Identity,
    pub cancel: CancelToken,
    identifier: Mutex<String>,
    progress: Mutex<(Option<f64>, String)>,
    slot: Mutex<Slot>,
    finished: Condvar,
}

impl Transfer {
    fn new(identity: Identity, identifier: &str) -> Self {
        Self {
            identity,
            cancel: CancelToken::new(),
            identifier: Mutex::new(identifier.into()),
            progress: Mutex::new((None, "Queued".into())),
            slot: Mutex::new(Slot::Pending),
            finished: Condvar::new(),
        }
    }

    pub fn identifier(&self) -> String {
        lock(&self.identifier).clone()
    }

    pub fn progress(&self) -> (Option<f64>, String) {
        lock(&self.progress).clone()
    }

    pub fn is_done(&self) -> bool {
        !matches!(*lock(&self.slot), Slot::Pending)
    }

    /// True when the transfer finished within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let (slot, _) = self
            .finished
            .wait_timeout_while(lock(&self.slot), timeout, |slot| {
                matches!(slot, Slot::Pending)
            })
            .unwrap_or_else(PoisonError::into_inner);
        !matches!(*slot, Slot::Pending)
    }

    fn finish(&self, result: Result<PathBuf>) {
        *lock(&self.slot) = Slot::Done(result);
        self.finished.notify_all();
    }

    fn take(&self) -> Option<Result<PathBuf>> {
        let mut slot = lock(&self.slot);
        match std::mem::replace(&mut *slot, Slot::Taken) {
            Slot::Done(result) => Some(result),
            other => {
                *slot = other;
                None
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub identity: Identity,
    /// `complete`, `paused` or `failed`.
    pub state: &'static str,
    /// The archive path when complete, else the user-facing reason.
    pub detail: String,
}

pub enum Selector<'a> {
    All,
    Identity(&'a Identity),
    Id(&'a str),
}

/// Serializes `resolve` across transfers and shares one rate-limit backoff.
struct RateLimited<'a> {
    client: &'a NexusClient,
    blocked_until: &'a Mutex<Option<Instant>>,
    cancel: &'a CancelToken,
}

impl TransferSource for RateLimited<'_> {
    fn version(&self) -> String {
        self.client.version().into()
    }

    fn resolve(&self, link: &NxmLink) -> Result<(Value, String)> {
        let mut blocked = lock(self.blocked_until);
        self.cancel.check()?;
        if blocked.is_some_and(|until| Instant::now() < until) {
            return Err(nexus_error(
                "Nexus transfer requests are waiting for rate-limit backoff.",
            ));
        }
        let result = self.client.resolve_link(link);
        if let Err(Error::Nexus {
            message,
            retry_after,
            ..
        }) = &result
            && crate::text::fold(message).contains("rate limit")
        {
            *blocked =
                Some(Instant::now() + Duration::from_secs_f64(retry_after.clamp(60.0, 86400.0)));
        }
        result
    }

    fn open(&self, request: NexusRequest, accepted: &[u16]) -> Result<NexusResponse> {
        self.client.open(request, accepted)
    }
}

pub struct Scheduler {
    library: Library,
    observer: Option<Arc<Observer>>,
    blocked_until: Arc<Mutex<Option<Instant>>>,
    transfers: Mutex<BTreeMap<Identity, Arc<Transfer>>>,
    pool: Arc<Pool>,
    enqueue_pool: Arc<Pool>,
    closed: AtomicBool,
}

impl Scheduler {
    pub fn new(library: Library, slots: usize, observer: Option<Arc<Observer>>) -> Result<Self> {
        if !(1..=8).contains(&slots) {
            return Err(Error::invalid(
                "Choose between one and eight simultaneous downloads.",
            ));
        }
        Ok(Self {
            library,
            observer,
            blocked_until: Arc::default(),
            transfers: Mutex::default(),
            pool: Arc::new(Pool::new(slots, "mod-download")),
            enqueue_pool: Arc::new(Pool::new(1, "mod-download-queue")),
            closed: AtomicBool::new(false),
        })
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    pub fn active(&self) -> bool {
        !lock(&self.transfers).is_empty()
    }

    pub fn transfers(&self) -> Vec<Arc<Transfer>> {
        lock(&self.transfers).values().cloned().collect()
    }

    fn matches(transfer: &Transfer, selector: &Selector) -> bool {
        match selector {
            Selector::All => true,
            Selector::Identity(identity) => transfer.identity == **identity,
            Selector::Id(id) => transfer.identifier() == *id,
        }
    }

    pub fn has(&self, selector: &Selector) -> bool {
        lock(&self.transfers)
            .values()
            .any(|transfer| Self::matches(transfer, selector))
    }

    /// Starts a transfer for `link` or resumes the queued job `identifier`. The scheduler keeps
    /// its own copy of the client, forgotten when the transfer ends.
    pub fn add(
        &self,
        client: Option<&NexusClient>,
        link: Option<&NxmLink>,
        identifier: &str,
    ) -> Result<Arc<Transfer>> {
        if self.closed.load(Ordering::SeqCst) || (link.is_none() && identifier.is_empty()) {
            return Err(Error::invalid(
                "Open the transfer queue and choose a Nexus file.",
            ));
        }
        let queue = self.queue();
        let identity: Identity = if identifier.is_empty() {
            let link = link.expect("checked above");
            (link.game.clone(), link.mod_id, link.file_id)
        } else {
            let job = queue.get(identifier)?;
            (job.game, job.mod_id, job.file_id)
        };
        let transfer = {
            let mut transfers = lock(&self.transfers);
            if transfers.contains_key(&identity) {
                return Err(Error::invalid(
                    "This file already has an active or queued transfer.",
                ));
            }
            if transfers.len() >= TRANSFER_LIMIT {
                return Err(Error::invalid(
                    "Background transfer requests reached their 100-file limit.",
                ));
            }
            let transfer = Arc::new(Transfer::new(identity.clone(), identifier));
            transfers.insert(identity.clone(), transfer.clone());
            transfer
        };
        let job = TransferJob {
            library: self.library.clone(),
            observer: self.observer.clone(),
            blocked_until: self.blocked_until.clone(),
            client: client.map(NexusClient::for_transfer),
            link: link.cloned(),
            transfer: transfer.clone(),
        };
        let pool = self.pool.clone();
        if let Err(error) = self
            .enqueue_pool
            .submit(Box::new(move || job.prepare(&pool)))
        {
            lock(&self.transfers).remove(&identity);
            return Err(error);
        }
        Ok(transfer)
    }

    fn queue(&self) -> DownloadQueue<'_> {
        DownloadQueue::new(&self.library).with_observer(self.observer.as_deref())
    }

    /// Asks matching transfers to stop at their next checkpoint.
    pub fn pause(&self, selector: &Selector) {
        for transfer in lock(&self.transfers).values() {
            if Self::matches(transfer, selector) {
                transfer.cancel.cancel();
            }
        }
    }

    /// Removes finished transfers and reports how each ended.
    pub fn poll(&self) -> Vec<Outcome> {
        let mut transfers = lock(&self.transfers);
        let mut outcomes = Vec::new();
        transfers.retain(|identity, transfer| {
            let Some(result) = transfer.take() else {
                return true;
            };
            let (state, detail) = match result {
                Ok(path) => ("complete", path.to_string_lossy().into_owned()),
                Err(error) if error.is_cancelled() => (
                    "paused",
                    "Background download paused; its checkpoint is retained.".into(),
                ),
                Err(
                    Error::Invalid(message)
                    | Error::DownloadFailed(message)
                    | Error::Nexus { message, .. }
                    | Error::MigrationInterrupted { message, .. }
                    | Error::Mo2MigrationFailed { message, .. },
                ) => ("failed", message),
                Err(_) => (
                    "failed",
                    "Background transfer failed. Retained data needs review/resume.".into(),
                ),
            };
            outcomes.push(Outcome {
                identity: identity.clone(),
                state,
                detail,
            });
            false
        });
        outcomes
    }

    /// Pauses everything, lets queued and running work checkpoint, then collects the results.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pause(&Selector::All);
        self.enqueue_pool.shutdown();
        self.pool.shutdown();
        self.poll();
    }
}

struct TransferJob {
    library: Library,
    observer: Option<Arc<Observer>>,
    blocked_until: Arc<Mutex<Option<Instant>>>,
    client: Option<NexusClient>,
    link: Option<NxmLink>,
    transfer: Arc<Transfer>,
}

impl TransferJob {
    fn queue(&self) -> DownloadQueue<'_> {
        DownloadQueue::new(&self.library).with_observer(self.observer.as_deref())
    }

    /// Runs on the single queue thread: persist the identity, then hand over to a stream slot.
    fn prepare(self, pool: &Pool) {
        let transfer = self.transfer.clone();
        let queued = (|| {
            if transfer.identifier().is_empty() {
                let link = self
                    .link
                    .as_ref()
                    .expect("add rejects an empty identifier without a link");
                *lock(&transfer.identifier) = self.queue().enqueue(link, &Op::none())?;
            }
            Ok(())
        })();
        match queued {
            Err(error) => transfer.finish(Err(error)),
            Ok(()) => {
                let finished = transfer.clone();
                if let Err(error) = pool.submit(Box::new(move || {
                    let result = self.work();
                    finished.finish(result);
                })) {
                    transfer.finish(Err(error));
                }
            }
        }
    }

    fn work(mut self) -> Result<PathBuf> {
        let transfer = &self.transfer;
        let progress = |fraction: Option<f64>, detail: &str| {
            *lock(&transfer.progress) = (fraction, detail.into());
        };
        let op = Op {
            cancel: &transfer.cancel,
            progress: &progress,
            checkpoint: &NoCheckpoint,
        };
        let result = {
            let limited = self.client.as_ref().map(|client| RateLimited {
                client,
                blocked_until: &self.blocked_until,
                cancel: &transfer.cancel,
            });
            self.queue().run(
                &transfer.identifier(),
                limited.as_ref().map(|c| c as &dyn TransferSource),
                self.link.as_ref(),
                &op,
            )
        };
        if let Some(client) = self.client.as_mut() {
            client.forget();
        }
        result
    }
}
