//! The precombine and previs stages on the regen job core: per-CELL and per-cluster jobs on the
//! caller's pool, admitted by the run's memory budget, writing their files through the run's sink.

use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use regen_core::{AssetJob, DataPath, ItemFailure, JobCx, JobKey, JobKind, JobRef, Jobs, MemoryBudget, Sink};

use crate::error::{PrevisError, Result};

/// What a stage's jobs share: the sink every file goes through, the budget and the cancel flag
/// (the run's, in a regen).
#[derive(Clone, Copy)]
pub struct StageJobs<'a> {
    pub sink: &'a Sink,
    pub budget: &'a MemoryBudget,
    pub cancel: &'a AtomicBool,
}

pub struct LocalJobs {
    sink: Sink,
    budget: MemoryBudget,
    cancel: AtomicBool,
}

impl LocalJobs {
    pub fn new(data_dir: &Path) -> Self {
        Self { sink: Sink::loose(data_dir.to_path_buf()), budget: MemoryBudget::default(), cancel: AtomicBool::new(false) }
    }

    pub fn jobs(&self) -> StageJobs<'_> {
        StageJobs { sink: &self.sink, budget: &self.budget, cancel: &self.cancel }
    }
}

impl StageJobs<'_> {
    /// The stage writes under `data_dir`: it must be the sink's root.
    pub(crate) fn check_root(&self, data_dir: &Path) -> Result<()> {
        if self.sink.data_root() != data_dir {
            return Err(PrevisError::invalid(format!(
                "output {} is not the sink's data root {}",
                data_dir.display(),
                self.sink.data_root().display()
            )));
        }
        Ok(())
    }

    /// Runs `run` on every item on the caller's pool, results in item order. `key` names the job
    /// (receipts carry it); `estimate` is its budget reservation.
    pub(crate) fn run<K: Kind, T: Send, O: Send>(
        &self,
        items: Vec<(T, String)>,
        estimate: impl Fn(&T) -> u64,
        run: &(dyn Fn(T, &JobCx<'_>) -> O + Sync),
        done: &(dyn Fn() + Sync),
    ) -> Result<Vec<O>> {
        let jobs: Vec<StageJob<'_, K, T, O>> = items
            .into_iter()
            .map(|(input, key)| {
                let estimate = estimate(&input);
                StageJob {
                    input: Mutex::new(Some(input)),
                    key: JobKey::new(K::KIND, key.as_bytes(), &[]),
                    estimate,
                    run,
                    kind: PhantomData,
                }
            })
            .collect();
        let runner = Jobs { workers: None, budget: self.budget, sink: self.sink, gpu: None, cancel: self.cancel };
        runner
            .run_with(&jobs, done)
            .into_iter()
            .map(|result| result.map_err(|failure| PrevisError::invalid(failure.to_string())))
            .collect()
    }
}

pub(crate) trait Kind: Send + Sync {
    const KIND: JobKind;
}

pub(crate) struct Cell;
impl Kind for Cell {
    const KIND: JobKind = JobKind::PrecombineCell;
}

pub(crate) struct Cluster;
impl Kind for Cluster {
    const KIND: JobKind = JobKind::PrevisCluster;
}

struct StageJob<'f, K, T, O> {
    input: Mutex<Option<T>>,
    key: JobKey,
    estimate: u64,
    run: &'f (dyn Fn(T, &JobCx<'_>) -> O + Sync),
    kind: PhantomData<fn() -> K>,
}

impl<K: Kind, T: Send, O: Send> AssetJob for StageJob<'_, K, T, O> {
    const KIND: JobKind = K::KIND;
    type Out = O;

    fn key(&self) -> JobKey {
        self.key
    }

    fn estimate(&self) -> u64 {
        self.estimate
    }

    fn run(&self, cx: &JobCx<'_>) -> std::result::Result<O, ItemFailure> {
        let input = self.input.lock().unwrap_or_else(|e| e.into_inner()).take().expect("a job runs once");
        Ok((self.run)(input, cx))
    }
}

pub(crate) fn put(cx: &JobCx<'_>, relative: &str, bytes: &[u8]) -> Result<()> {
    put_by(cx.sink(), cx.by(), relative, bytes)
}

pub(crate) fn put_by(sink: &Sink, by: JobRef, relative: &str, bytes: &[u8]) -> Result<()> {
    let at = DataPath::new(relative).map_err(|e| PrevisError::invalid(e.to_string()))?;
    sink.put(&at, bytes, by).map(drop).map_err(|e| PrevisError::invalid(e.to_string()))
}
