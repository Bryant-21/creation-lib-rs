//! A stage builds its jobs in plan order and calls [`Jobs::run`]; results come back in that order, so the worker count
//! never changes what a stage does with them.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::budget::{MemoryBudget, MIB};
use crate::gpu::GpuThread;
use crate::sink::{Receipt, Sink};

/// Bumped by hand whenever a converter changes its output, so every cached job re-runs.
pub const CONVERTER_EPOCH: u32 = 1;

macro_rules! job_kinds {
    ($($kind:ident => $label:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum JobKind {
            $($kind,)*
        }

        impl JobKind {
            pub fn label(self) -> &'static str {
                match self {
                    $(JobKind::$kind => $label,)*
                }
            }

            pub fn from_label(label: &str) -> Option<Self> {
                match label {
                    $($label => Some(JobKind::$kind),)*
                    _ => None,
                }
            }
        }
    };
}

job_kinds! {
    Sound => "sound",
    TextureGroup => "texture_group",
    Material => "material",
    Nif => "nif",
    Hkx => "hkx",
    HkxPass => "hkx_pass",
    Facegen => "facegen",
    LodTile => "lod_tile",
    PrecombineCell => "precombine_cell",
    PrevisCluster => "previs_cluster",
    // A whole plan stage not split into jobs (the taps key it).
    Stage => "stage",
}

impl JobKind {
    /// Bytes a job of this kind holds while it runs, from its input size. One place, so telemetry that compares
    /// estimates with sampled RSS recalibrates one number per kind.
    pub fn estimate(self, input_bytes: u64) -> u64 {
        match self {
            JobKind::Sound | JobKind::Facegen => input_bytes.saturating_add(MIB),
            JobKind::Material | JobKind::Stage => MIB,
            // Probe over 479 FO76/Skyrim/FNV/Starfield NIFs (peak heap per conversion): large files run 82-96x their
            // size (76 MiB SCOL: 6.4 GiB), mid-size ones up to 270x, small ones up to 58 MiB. This covers 409/413
            // non-Starfield samples. Starfield geometry lives in external .mesh files, so its NIF size under-reads (up
            // to ~20x).
            JobKind::Nif => input_bytes.saturating_mul(128).saturating_add(64 * MIB),
            // Probe (1-worker peak working set less the ~300 MiB stage baseline): the largest FO76 bundle (16 MiB of BC7
            // d/g/l/n/r) peaks ~570 MiB, a 2048^2 terrain job (~22 MiB) ~520 MiB. f32 RGBA alone is 16 bytes a texel
            // against BC7's 1, before mips and the encoded copy.
            JobKind::TextureGroup => input_bytes.saturating_mul(36).saturating_add(16 * MIB),
            JobKind::Hkx | JobKind::HkxPass => input_bytes.saturating_mul(4).saturating_add(MIB),
              // A LOD quad reads a world region, not one file: the LOD driver states its working set by pass and level.
            JobKind::LodTile => input_bytes,
            JobKind::PrecombineCell | JobKind::PrevisCluster => input_bytes.saturating_add(64 * MIB),
        }
    }

    /// A NIF job whose conversion keeps `serialized_bytes` of its input as the file's bytes from read to write (FO76 ->
    /// FO4 shape geometry and transform keys); the rest is decoded normally. Measured over every FO76 NIF outside
    /// `meshes/precombined`: the serialized part peaks at 3-7x (a 76 MiB SCOL: 275 MiB), under the Havok collision
    /// rebuild up to 14x. No file peaks above this.
    pub fn nif_estimate(input_bytes: u64, serialized_bytes: u64) -> u64 {
        JobKind::Nif
            .estimate(input_bytes.saturating_sub(serialized_bytes))
            .saturating_add(serialized_bytes.saturating_mul(8))
    }
}

/// blake3 of (kind, [`CONVERTER_EPOCH`], the job's typed params, the content hash of every input).
/// Two jobs with equal keys produce equal outputs; that is what lets the receipt store skip one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobKey(pub [u8; 32]);

impl JobKey {
    pub fn new(kind: JobKind, params: &[u8], inputs: &[[u8; 32]]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(kind.label().as_bytes());
        hasher.update(&CONVERTER_EPOCH.to_le_bytes());
        hasher.update(&(params.len() as u64).to_le_bytes());
        hasher.update(params);
        for input in inputs {
            hasher.update(input);
        }
        Self(*hasher.finalize().as_bytes())
    }

    pub fn to_hex(self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        blake3::Hash::from_hex(hex).ok().map(|hash| Self(*hash.as_bytes()))
    }
}

impl std::fmt::Debug for JobKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JobKey({})", &self.to_hex()[..16])
    }
}

/// The content hash of an input file for a [`JobKey`]; an unreadable file hashes as all zeroes, so
/// a missing input still gives a stable key (the job reports the failure).
pub fn content_hash(path: &Path) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    match hasher.update_mmap(path) {
        Ok(_) => *hasher.finalize().as_bytes(),
        // An archived input has no real file to map.
        Err(_) => source_vfs::read(path).map_or([0; 32], |bytes| *blake3::hash(&bytes).as_bytes()),
    }
}

/// A cheap stand-in for [`content_hash`]: blake3 of the file's size and modification time (all zeroes
/// when it cannot be read). It opens nothing, so a pass-through job does not read its input twice.
/// shortcut: an edit that keeps size and mtime is missed; `--verify-cache` catches it, and keys move
/// to content hashes once the source index carries them.
pub fn input_fingerprint(path: &Path) -> [u8; 32] {
    let Ok(len) = source_vfs::len(path) else { return [0; 32] };
    let mtime = source_vfs::modified(path).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&len.to_le_bytes());
    hasher.update(&mtime.as_nanos().to_le_bytes());
    *hasher.finalize().as_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobRef {
    pub kind: JobKind,
    pub key: JobKey,
}

/// A job that did not produce its output. It is a value, not a log line, so the caller counts and
/// reports every one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ItemFailure {
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// High-priority jobs start before low-priority ones; within a priority, the largest job that fits
/// the budget, plan order among equal estimates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    #[default]
    Low,
    High,
}

pub trait AssetJob: Send + Sync {
    const KIND: JobKind;
    /// Workers that take a stage's largest jobs first; the others take its smallest. `None` is every worker. A kind
    /// whose large jobs wait on the GPU service sets it, so the other workers do small jobs meanwhile.
    const LARGE_LANES: Option<usize> = None;
    /// The typed product: what later stages need besides the files (receipts are in the sink).
    type Out: Send;

    fn key(&self) -> JobKey;
    /// Bytes for budget admission; normally `Self::KIND.estimate(input bytes)`.
    fn estimate(&self) -> u64;
    fn priority(&self) -> Priority {
        Priority::Low
    }
    /// Writes only through `cx.sink()`.
    fn run(&self, cx: &JobCx<'_>) -> Result<Self::Out, ItemFailure>;

    /// Cold jobs can derive their key from an input they already need to execute.
    fn run_uncached<'a>(&self, context: impl FnOnce(JobKey) -> JobCx<'a>) -> Result<Self::Out, ItemFailure> {
        self.run(&context(self.key()))
    }

    /// Whether this finished job's files may stand in for a later run of the same key. Say yes only when the files are
    /// the job's whole effect: its key covers every input and [`AssetJob::cached`] rebuilds the product from them.
    fn cacheable(&self, _out: &Self::Out) -> bool {
        false
    }

    /// The product of a cache hit, from the receipts of the adopted files (the job's own
    /// files, in the order it wrote them); `None` runs the job.
    fn cached(&self, _outputs: &[Receipt]) -> Option<Self::Out> {
        None
    }
}

pub struct JobCx<'r> {
    by: JobRef,
    sink: &'r Sink,
    gpu: Option<&'r Arc<GpuThread>>,
}

impl<'r> JobCx<'r> {
    pub fn by(&self) -> JobRef {
        self.by
    }

    pub fn sink(&self) -> &'r Sink {
        self.sink
    }

    pub fn gpu(&self) -> Option<&'r Arc<GpuThread>> {
        self.gpu
    }
}

type JobResult<J> = Result<<J as AssetJob>::Out, ItemFailure>;

pub struct Jobs<'r> {
    /// Worker threads; inside a pool already, that pool is used as is.
    pub workers: Option<usize>,
    pub budget: &'r MemoryBudget,
    pub sink: &'r Sink,
    pub gpu: Option<&'r Arc<GpuThread>>,
    /// Once set, jobs that have not started report [`ItemFailure::Cancelled`].
    pub cancel: &'r AtomicBool,
}

impl Jobs<'_> {
    pub fn run<J: AssetJob>(&self, jobs: &[J]) -> Vec<Result<J::Out, ItemFailure>> {
        self.run_with(jobs, || {})
    }

    pub fn run_with<J: AssetJob>(&self, jobs: &[J], done: impl Fn() + Sync) -> Vec<Result<J::Out, ItemFailure>> {
        // The injector: an idle worker takes, from the highest priority with work left, the largest
        // job that fits the budget's free bytes (plan order among equal estimates). Only when nothing
        // fits does it take the smallest and wait for room, so one big job never holds idle workers
        // that small jobs could use (head-of-line blocking). With `LARGE_LANES`, only that many
        // workers pick this way; the others take the smallest job, from the other end of the queue.
        let estimates: Vec<u64> = jobs.iter().map(|job| job.estimate().clamp(1, self.budget.total())).collect();
        let mut queues: [BTreeMap<u64, VecDeque<usize>>; 2] = Default::default();
        for (index, job) in jobs.iter().enumerate() {
            let queue = usize::from(job.priority() == Priority::Low);
            queues[queue].entry(estimates[index]).or_default().push_back(index);
        }
        let lanes = J::LARGE_LANES.unwrap_or(usize::MAX);
        // The queues and the large lanes in use. The pick and the reservation happen under one lock,
        // so two idle workers never both count the same free bytes.
        let state = Mutex::new((queues, 0usize));
        let next = |leaves_lane: bool| {
            let mut state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (queues, in_lanes) = &mut *state;
            *in_lanes -= usize::from(leaves_lane);
            let queue = queues.iter_mut().find(|queue| !queue.is_empty())?;
            let free = self.budget.available();
            let lane = *in_lanes < lanes;
            let fitting = if lane { queue.range(..=free).next_back() } else { queue.range(..=free).next() };
            let fitting = fitting.map(|(&estimate, _)| estimate);
            // A waiter must not reserve a large job while smaller queued jobs could fit
            // after the next release: that strands workers for the rest of the stage.
            let estimate = fitting.or_else(|| queue.first_key_value().map(|(&estimate, _)| estimate))?;
            let indices = queue.get_mut(&estimate)?;
            let index = indices.pop_front()?;
            if indices.is_empty() {
                queue.remove(&estimate);
            }
            *in_lanes += usize::from(lane);
            let permit = fitting.and_then(|estimate| self.budget.try_acquire(estimate));
            Some((index, permit, lane))
        };
        let results: Vec<Mutex<Option<JobResult<J>>>> = jobs.iter().map(|_| Mutex::new(None)).collect();
        let worker = || {
            let mut lane = false;
            while let Some((index, permit, in_lane)) = next(lane) {
                lane = in_lane;
                let job = &jobs[index];
                let result = if self.cancel.load(Ordering::Relaxed) {
                    Err(ItemFailure::Cancelled)
                } else {
                    let _permit = permit.unwrap_or_else(|| self.budget.acquire(estimates[index]));
                    let mut started = None;
                    let mut context = |key| {
                        started = Some(std::time::Instant::now());
                        JobCx { by: JobRef { kind: J::KIND, key }, sink: self.sink, gpu: self.gpu }
                    };
                    let result = match self.sink.cache() {
                        Some(cache) => cache.run(job, &context(job.key()), self.sink),
                        None => job.run_uncached(context),
                    };
                    if let Some(started) = started {
                        self.budget.note_job(started.elapsed());
                    }
                    result
                };
                *results[index].lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
                done();
            }
        };
        mk_core::worker_pool::install(self.workers, || {
            let loops = rayon::current_num_threads().min(jobs.len());
            rayon::scope(|scope| {
                for _ in 0..loops {
                    scope.spawn(|_| worker());
                }
            });
        })
        .unwrap_or_else(|_| worker());
        if let Some(cache) = self.sink.cache() {
            // shortcut: a failed index write only costs the next run its hits; nothing reports it.
            let _ = cache.persist(J::KIND);
        }
        results
            .into_iter()
            .map(|slot| {
                slot.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner()).expect("every job ran")
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::DataPath;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    struct Archived;

    impl source_vfs::Source for Archived {
        fn read(&self, _key: &str) -> std::io::Result<Vec<u8>> {
            Ok(b"facegen".to_vec())
        }
        fn has_file(&self, key: &str) -> bool {
            key == "a.dds"
        }
        fn has_dir(&self, _key: &str) -> bool {
            false
        }
        fn keys_under(&self, _prefix: &str) -> Vec<&str> {
            vec!["a.dds"]
        }
    }

    /// FaceGen copied straight out of FO4's BA2s has no real file to map: hashing it as zeroes left
    /// the cache key blind to the bytes.
    #[test]
    fn archived_inputs_hash_their_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("mount");
        let _mount = source_vfs::mount(&root, Arc::new(Archived));
        assert_eq!(content_hash(&root.join("a.dds")), *blake3::hash(b"facegen").as_bytes());
        assert_eq!(content_hash(&root.join("missing.dds")), [0; 32]);
    }

    struct Write {
        name: String,
        priority: Priority,
        estimate: u64,
        started: Arc<Mutex<Vec<String>>>,
        live: Arc<AtomicU64>,
        peak: Arc<AtomicU64>,
    }

    impl AssetJob for Write {
        const KIND: JobKind = JobKind::Sound;
        type Out = String;

        fn key(&self) -> JobKey {
            JobKey::new(Self::KIND, self.name.as_bytes(), &[])
        }

        fn estimate(&self) -> u64 {
            self.estimate
        }

        fn priority(&self) -> Priority {
            self.priority
        }

        fn run(&self, cx: &JobCx<'_>) -> Result<String, ItemFailure> {
            self.started.lock().unwrap().push(self.name.clone());
            let now = self.live.fetch_add(self.estimate, Ordering::SeqCst) + self.estimate;
            self.peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.live.fetch_sub(self.estimate, Ordering::SeqCst);
            if self.name == "bad" {
                return Err(ItemFailure::Failed("bad job".into()));
            }
            let at = DataPath::new(&format!("Sound/{}.wav", self.name)).unwrap();
            cx.sink().put(&at, self.name.as_bytes(), cx.by()).map_err(|e| ItemFailure::Failed(e.to_string()))?;
            Ok(self.name.to_uppercase())
        }
    }

    fn jobs(names: &[(&str, Priority)], estimate: u64) -> (Vec<Write>, Arc<Mutex<Vec<String>>>, Arc<AtomicU64>) {
        let started = Arc::new(Mutex::new(Vec::new()));
        let live = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let jobs = names
            .iter()
            .map(|(name, priority)| Write {
                name: name.to_string(),
                priority: *priority,
                estimate,
                started: Arc::clone(&started),
                live: Arc::clone(&live),
                peak: Arc::clone(&peak),
            })
            .collect();
        (jobs, started, peak)
    }

    #[test]
    fn results_keep_plan_order_failures_are_values_and_the_budget_bounds_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let budget = MemoryBudget::new(30);
        let cancel = AtomicBool::new(false);
        let names: Vec<String> = (0..24).map(|i| format!("s{i:02}")).collect();
        let mut plan: Vec<(&str, Priority)> = names.iter().map(|n| (n.as_str(), Priority::Low)).collect();
        plan.insert(3, ("bad", Priority::Low));
        let (jobs, _, peak) = jobs(&plan, 10);
        let runner = Jobs { workers: Some(8), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        let done = AtomicUsize::new(0);
        let results = runner.run_with(&jobs, || {
            done.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(done.load(Ordering::Relaxed), 25);
        assert_eq!(results[3], Err(ItemFailure::Failed("bad job".into())));
        assert_eq!(results[0], Ok("S00".into()));
        assert_eq!(results[24], Ok("S23".into()));
        assert!(peak.load(Ordering::SeqCst) <= 30, "at most three 10-byte jobs at once");
        assert_eq!(sink.receipts().len(), 24);
    }

    #[test]
    fn high_priority_jobs_start_first_and_cancel_stops_new_starts() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let budget = MemoryBudget::default();
        let cancel = AtomicBool::new(false);
        let plan = [("a", Priority::Low), ("b", Priority::High), ("c", Priority::Low), ("d", Priority::High)];
        let (jobs, started, _) = jobs(&plan, 1);
        let runner = Jobs { workers: Some(1), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        runner.run(&jobs);
        assert_eq!(*started.lock().unwrap(), ["b", "d", "a", "c"]);

        cancel.store(true, Ordering::Relaxed);
        let (jobs, started, _) = jobs_named(&["e"]);
        assert_eq!(runner.run(&jobs), vec![Err(ItemFailure::Cancelled)]);
        assert!(started.lock().unwrap().is_empty());
    }

    /// Logs `(name, bytes in flight)` when it starts; `big1` then holds its reservation until a small job has started,
    /// so the second worker's pick happens while big2 cannot fit.
    struct Fill {
        name: &'static str,
        estimate: u64,
        budget: Arc<MemoryBudget>,
        log: Arc<(Mutex<Vec<(&'static str, u64)>>, std::sync::Condvar)>,
    }

    impl AssetJob for Fill {
        const KIND: JobKind = JobKind::Sound;
        type Out = ();

        fn key(&self) -> JobKey {
            JobKey::new(Self::KIND, self.name.as_bytes(), &[])
        }

        fn estimate(&self) -> u64 {
            self.estimate
        }

        fn run(&self, _: &JobCx<'_>) -> Result<(), ItemFailure> {
            let (log, started) = &*self.log;
            log.lock().unwrap().push((self.name, self.budget.in_flight()));
            started.notify_all();
            if self.name == "big1" {
                let small_started = |log: &[(&str, u64)]| log.iter().any(|(name, _)| name.starts_with('s'));
                let (log, _) = started
                    .wait_timeout_while(log.lock().unwrap(), std::time::Duration::from_secs(30), |log| !small_started(log))
                    .unwrap();
                if !small_started(&log) {
                    return Err(ItemFailure::Failed("no small job started while big1 ran".into()));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn a_big_job_waiting_for_room_never_holds_back_small_ones_that_fit() {
        for resident in [0, 100] {
            let dir = tempfile::tempdir().unwrap();
            let sink = Sink::loose(dir.path().join("data"));
            let budget = Arc::new(MemoryBudget::new(100 + resident));
            let _cache = budget.hold_resident(resident);
            let cancel = AtomicBool::new(false);
            let log = Arc::new((Mutex::new(Vec::new()), std::sync::Condvar::new()));
            let job = |name, estimate| Fill { name, estimate, budget: Arc::clone(&budget), log: Arc::clone(&log) };
            let jobs = [job("big1", 80), job("big2", 80), job("s1", 10), job("s2", 10), job("s3", 10)];
            let runner = Jobs { workers: Some(2), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
            let results = runner.run(&jobs);
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            let log = log.0.lock().unwrap().clone();
            let at = |name: &str| log.iter().position(|(started, _)| *started == name).unwrap();
            assert_eq!(log[at("s1")], ("s1", 90), "the largest fitting job (big1) was admitted first and s1 filled the room beside it");
            assert!(at("s1") < at("big2"), "a small job fills the room big2 cannot use: {log:?}");
            assert!(log.iter().all(|&(_, in_flight)| in_flight <= 100), "{log:?}");
        }
    }

    #[test]
    fn oversized_waiters_do_not_occupy_workers_needed_by_fitting_jobs() {
        struct Mixed<'a> {
            estimate: u64,
            budget: &'a MemoryBudget,
            activity: &'a (Mutex<(usize, usize)>, std::sync::Condvar),
        }
        impl AssetJob for Mixed<'_> {
            const KIND: JobKind = JobKind::PrevisCluster;
            type Out = ();
            fn key(&self) -> JobKey { JobKey::new(Self::KIND, &self.estimate.to_le_bytes(), &[]) }
            fn estimate(&self) -> u64 { self.estimate }
            fn run(&self, _: &JobCx<'_>) -> Result<(), ItemFailure> {
                assert!(self.budget.in_flight() <= 100);
                if self.estimate > 100 { return Ok(()); }
                let (activity, changed) = self.activity;
                let mut state = activity.lock().unwrap();
                state.0 += 1;
                state.1 = state.1.max(state.0);
                changed.notify_all();
                if self.estimate == 85 {
                    drop(state);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    state = activity.lock().unwrap();
                } else {
                    state = changed.wait_timeout_while(state, std::time::Duration::from_secs(2), |state| state.1 < 8).unwrap().0;
                }
                state.0 -= 1;
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let budget = MemoryBudget::new(120);
        let _resident = budget.hold_resident(20);
        let activity = (Mutex::new((0, 0)), std::sync::Condvar::new());
        let cancel = AtomicBool::new(false);
        let estimates = [vec![200; 6], vec![85, 15], vec![10; 16]].concat();
        let jobs: Vec<_> = estimates.into_iter().map(|estimate| Mixed { estimate, budget: &budget, activity: &activity }).collect();
        let runner = Jobs { workers: Some(8), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        assert!(runner.run(&jobs).iter().all(Result::is_ok));
        assert_eq!(activity.0.lock().unwrap().1, 8, "all eight workers can run jobs that fit beside the resident cache");
        assert_eq!(budget.in_flight(), 0);
    }

    /// Logs its name when it starts; `big1` then waits until two small jobs have started.
    struct Lane {
        name: &'static str,
        estimate: u64,
        log: Arc<(Mutex<Vec<&'static str>>, std::sync::Condvar)>,
    }

    impl AssetJob for Lane {
        const KIND: JobKind = JobKind::Sound;
        const LARGE_LANES: Option<usize> = Some(1);
        type Out = ();

        fn key(&self) -> JobKey {
            JobKey::new(Self::KIND, self.name.as_bytes(), &[])
        }

        fn estimate(&self) -> u64 {
            self.estimate
        }

        fn run(&self, _: &JobCx<'_>) -> Result<(), ItemFailure> {
            let (log, started) = &*self.log;
            log.lock().unwrap().push(self.name);
            started.notify_all();
            if self.name == "big1" {
                let two_small = |log: &[&str]| log.iter().filter(|name| name.starts_with('s')).count() >= 2;
                let (log, _) = started
                    .wait_timeout_while(log.lock().unwrap(), std::time::Duration::from_secs(5), |log| !two_small(log))
                    .unwrap();
                if !two_small(&log) {
                    return Err(ItemFailure::Failed("no worker took small jobs while big1 ran".into()));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn beyond_the_large_lanes_workers_take_the_smallest_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let budget = MemoryBudget::new(1000);
        let cancel = AtomicBool::new(false);
        let log = Arc::new((Mutex::new(Vec::new()), std::sync::Condvar::new()));
        let job = |name, estimate| Lane { name, estimate, log: Arc::clone(&log) };
        let jobs = [job("s3", 3), job("big2", 40), job("s1", 1), job("big1", 50), job("s2", 2)];
        let runner = Jobs { workers: Some(2), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        let results = runner.run(&jobs);
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        let log = log.0.lock().unwrap().clone();
        let at = |name: &str| log.iter().position(|started| *started == name).unwrap();
        assert!(at("s1") < at("s2") && at("s2") < at("big2"), "one lane ran big1 while the other worker went smallest first: {log:?}");
        assert_eq!(log.len(), 5, "every job ran once: {log:?}");
    }

    fn jobs_named(names: &[&str]) -> (Vec<Write>, Arc<Mutex<Vec<String>>>, Arc<AtomicU64>) {
        let plan: Vec<(&str, Priority)> = names.iter().map(|n| (*n, Priority::Low)).collect();
        jobs(&plan, 1)
    }

    #[test]
    fn job_keys_cover_kind_params_and_inputs() {
        let base = JobKey::new(JobKind::Sound, b"p", &[[1; 32]]);
        assert_eq!(base, JobKey::new(JobKind::Sound, b"p", &[[1; 32]]));
        assert_ne!(base, JobKey::new(JobKind::Nif, b"p", &[[1; 32]]));
        assert_ne!(base, JobKey::new(JobKind::Sound, b"q", &[[1; 32]]));
        assert_ne!(base, JobKey::new(JobKind::Sound, b"p", &[[2; 32]]));
        assert_eq!(JobKey::from_hex(&base.to_hex()), Some(base));
        assert_eq!(JobKind::from_label(JobKind::PrevisCluster.label()), Some(JobKind::PrevisCluster));
    }
}

