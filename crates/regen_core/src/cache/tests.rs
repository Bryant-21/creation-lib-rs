use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

use super::*;
use crate::budget::MemoryBudget;
use crate::jobs::{ItemFailure, Jobs};

/// Writes `files` (name → bytes). `key_input` is what the key covers; `bytes` is what it writes, so a
/// test can change an input the key misses.
struct Put {
    name: &'static str,
    key_input: &'static str,
    files: Vec<(&'static str, String)>,
    ran: Arc<AtomicUsize>,
    cacheable: bool,
}

impl AssetJob for Put {
    const KIND: JobKind = JobKind::Sound;
    type Out = &'static str;

    fn key(&self) -> JobKey {
        JobKey::new(Self::KIND, format!("{}|{}", self.name, self.key_input).as_bytes(), &[])
    }

    fn estimate(&self) -> u64 {
        1
    }

    fn run(&self, cx: &JobCx<'_>) -> Result<&'static str, ItemFailure> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        for (path, bytes) in &self.files {
            match cx.sink().put(&DataPath::new(path).unwrap(), bytes.as_bytes(), cx.by()) {
                Ok(_) | Err(crate::sink::SinkError::Duplicate { .. }) => {}
                Err(error) => return Err(ItemFailure::Failed(error.to_string())),
            }
        }
        Ok("ran")
    }

    fn cacheable(&self, _: &&'static str) -> bool {
        self.cacheable
    }

    fn cached(&self, outputs: &[Receipt]) -> Option<&'static str> {
        assert!(outputs.iter().all(|r| r.by.key == self.key()));
        Some("cached")
    }
}

fn put(name: &'static str, files: &[(&'static str, &str)], ran: &Arc<AtomicUsize>) -> Put {
    Put {
        name,
        key_input: "",
        files: files.iter().map(|(p, b)| (*p, b.to_string())).collect(),
        ran: Arc::clone(ran),
        cacheable: true,
    }
}

fn run(mod_root: &Path, mode: CacheMode, jobs: &[Put]) -> (Vec<&'static str>, CacheStats, Vec<Receipt>) {
    let cache = Cache::load(mod_root, mode);
    let sink = Sink::loose(mod_root.join("data")).with_cache(cache);
    let budget = MemoryBudget::new(64);
    let cancel = AtomicBool::new(false);
    let runner = Jobs { workers: Some(2), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
    let stats_before = sink.cache().unwrap().stats();
    assert_eq!(stats_before, CacheStats::default());
    let out = runner.run(jobs).into_iter().map(|r| r.unwrap()).collect();
    crate::sink::store_receipts(mod_root, &sink.receipts()).unwrap();
    (out, last_log(mod_root), sink.receipts())
}

fn entries(mod_root: &Path) -> Vec<PathBuf> {
    let dir = mod_root.join(CACHE_DIR).join(hex(&code_hash()));
    let Ok(shards) = fs::read_dir(dir) else { return Vec::new() };
    shards.flatten().flat_map(|s| fs::read_dir(s.path()).unwrap().flatten().map(|f| f.path())).collect()
}

fn last_log(mod_root: &Path) -> CacheStats {
    read_log(mod_root).last().map(|(_, stats)| *stats).unwrap_or_default()
}

#[test]
fn a_warm_run_adopts_unchanged_outputs_and_reruns_a_job_whose_file_changed() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let jobs = || vec![put("a", &[("Sound/a.wav", "A"), ("Sound/a2.wav", "A2")], &ran), put("b", &[("Sound/b.wav", "B")], &ran)];

    let (out, stats, cold) = run(dir.path(), CacheMode::On, &jobs());
    assert_eq!(out, ["ran", "ran"]);
    assert_eq!((stats.hits, stats.ran, stats.committed), (0, 2, 2));

    let (out, stats, warm) = run(dir.path(), CacheMode::On, &jobs());
    assert_eq!(out, ["cached", "cached"]);
    assert_eq!((stats.hits, stats.ran), (2, 0));
    assert_eq!(ran.load(Ordering::SeqCst), 2, "no job ran warm");
    assert_eq!(cold, warm, "the adopted receipts are the cold run's");

    // A post stage changed b.wav after b wrote it: b runs again, a stays cached.
    fs::write(dir.path().join("data/Sound/b.wav"), "post").unwrap();
    let (out, stats, _) = run(dir.path(), CacheMode::On, &jobs());
    assert_eq!(out, ["cached", "ran"]);
    assert_eq!((stats.hits, stats.ran), (1, 1));
    assert_eq!(source_vfs::read_to_string(dir.path().join("data/Sound/b.wav")).unwrap(), "B");

    fs::remove_file(dir.path().join("data/Sound/a2.wav")).unwrap();
    let (out, _, _) = run(dir.path(), CacheMode::On, &jobs());
    assert_eq!(out, ["ran", "cached"]);
    assert!(dir.path().join("data/Sound/a2.wav").is_file());
}

#[test]
fn a_changed_key_misses_and_jobs_that_do_not_opt_in_always_run() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    run(dir.path(), CacheMode::On, &[put("a", &[("Sound/a.wav", "A")], &ran)]);
    let mut changed = put("a", &[("Sound/a.wav", "A")], &ran);
    changed.key_input = "new source";
    assert_eq!(run(dir.path(), CacheMode::On, &[changed]).0, ["ran"]);

    let dir = tempfile::tempdir().unwrap();
    let mut opted_out = put("a", &[("Sound/a.wav", "A")], &ran);
    opted_out.cacheable = false;
    run(dir.path(), CacheMode::On, std::slice::from_ref(&opted_out));
    assert_eq!(run(dir.path(), CacheMode::On, &[opted_out]).0, ["ran"]);
}

#[test]
fn an_index_of_another_build_or_a_damaged_one_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let job = || put("a", &[("Sound/a.wav", "A")], &ran);
    run(dir.path(), CacheMode::On, &[job()]);
    let [entry] = &entries(dir.path())[..] else { panic!("one entry") };
    let key = job().key();
    assert!(Cache::load(dir.path(), CacheMode::On).entry(&key).is_some());
    let text = source_vfs::read_to_string(entry).unwrap();
    fs::write(entry, text.replace("\town", "\tmine")).unwrap();
    assert!(Cache::load(dir.path(), CacheMode::On).entry(&key).is_none(), "a damaged entry is a miss");
    assert_eq!(run(dir.path(), CacheMode::On, &[job()]).0, ["ran"]);

    // Another build's index is not read, and loading the cache removes it.
    let other = Cache::load_with_code(dir.path(), CacheMode::On, [9; 32]);
    assert!(other.entry(&key).is_none());
    assert!(entries(dir.path()).is_empty());
}

#[test]
fn off_mode_runs_everything_and_writes_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    run(dir.path(), CacheMode::Off, &[put("a", &[("Sound/a.wav", "A")], &ran)]);
    assert!(!dir.path().join(CACHE_DIR).exists());
    run(dir.path(), CacheMode::On, &[put("a", &[("Sound/a.wav", "A")], &ran)]);
    assert_eq!(run(dir.path(), CacheMode::Off, &[put("a", &[("Sound/a.wav", "A")], &ran)]).0, ["ran"]);
}

#[test]
fn verify_reruns_hits_and_reports_an_input_the_key_missed() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    run(dir.path(), CacheMode::On, &[put("a", &[("Sound/a.wav", "A")], &ran), put("b", &[("Sound/b.wav", "B")], &ran)]);

    let (out, stats, _) = run(dir.path(), CacheMode::Verify, &[put("a", &[("Sound/a.wav", "A")], &ran), put("b", &[("Sound/b.wav", "B")], &ran)]);
    assert_eq!(out, ["ran", "ran"]);
    assert_eq!((stats.verified, stats.mismatches), (2, 0));
    assert!(!dir.path().join(CACHE_MISMATCHES).exists());

    // b's bytes changed but its key did not (an input outside the key): a cache-key bug.
    let (_, stats, _) = run(dir.path(), CacheMode::Verify, &[put("a", &[("Sound/a.wav", "A")], &ran), put("b", &[("Sound/b.wav", "B2")], &ran)]);
    assert_eq!((stats.verified, stats.mismatches), (2, 1));
    let mismatches = source_vfs::read_to_string(dir.path().join(CACHE_MISMATCHES)).unwrap();
    assert!(mismatches.starts_with("sound\t") && mismatches.contains("sound/b.wav\tdiffers"), "{mismatches}");
}

struct Rewriter(Arc<AtomicUsize>);

impl AssetJob for Rewriter {
    const KIND: JobKind = JobKind::HkxPass;
    type Out = ();

    fn key(&self) -> JobKey {
        JobKey::new(Self::KIND, b"rewriter", &[])
    }

    fn estimate(&self) -> u64 {
        1
    }

    fn run(&self, cx: &JobCx<'_>) -> Result<(), ItemFailure> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let at = DataPath::new("Sound/a.wav").unwrap();
        let prev = cx.sink().receipt(&at).unwrap();
        cx.sink().rewrite(&at, &prev, b"rewritten", cx.by()).unwrap();
        cx.sink().put(&DataPath::new("Sound/own.wav").unwrap(), b"own", cx.by()).unwrap();
        Ok(())
    }

    fn cacheable(&self, _: &()) -> bool {
        true
    }

    fn cached(&self, _: &[Receipt]) -> Option<()> {
        Some(())
    }
}

#[test]
fn a_job_that_rewrites_a_foreign_file_is_never_cached() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let rewrites = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let sink = Sink::loose(dir.path().join("data")).with_cache(Cache::load(dir.path(), CacheMode::On));
        let budget = MemoryBudget::new(64);
        let cancel = AtomicBool::new(false);
        let runner = Jobs { workers: Some(1), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        runner.run(&[put("a", &[("Sound/a.wav", "A")], &ran)]);
        runner.run(&[Rewriter(Arc::clone(&rewrites))]);
    }
    assert_eq!(rewrites.load(Ordering::SeqCst), 2);
    // a's file was rewritten after a finished, so a ran again as well.
    assert_eq!(ran.load(Ordering::SeqCst), 2);
    assert_eq!(source_vfs::read(dir.path().join("data/Sound/a.wav")).unwrap(), b"rewritten");
}

#[test]
fn a_shared_file_is_adopted_by_a_hit_when_its_first_writer_left_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let first = || put("first", &[("Textures/flat_n.dds", "N"), ("Meshes/first.nif", "1")], &ran);
    let second = || put("second", &[("Textures/flat_n.dds", "N"), ("Meshes/second.nif", "2")], &ran);
    // One worker, plan order: first claims the shared normal map.
    let one_worker = |jobs: &[Put]| {
        let sink = Sink::loose(dir.path().join("data")).with_cache(Cache::load(dir.path(), CacheMode::On));
        let budget = MemoryBudget::new(64);
        let cancel = AtomicBool::new(false);
        let runner = Jobs { workers: Some(1), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
        let out: Vec<_> = runner.run(jobs).into_iter().map(Result::unwrap).collect();
        (out, sink.receipts())
    };
    one_worker(&[first(), second()]);
    let (out, receipts) = one_worker(&[second()]);
    assert_eq!(out, ["cached"]);
    let paths: Vec<_> = receipts.iter().map(|r| r.path.as_str().to_string()).collect();
    assert_eq!(paths, ["Meshes/second.nif", "Textures/flat_n.dds"], "the shared file is still produced");

    let (out, receipts) = one_worker(&[first(), second()]);
    assert_eq!(out, ["cached", "cached"]);
    assert_eq!(receipts.len(), 3);
    assert_eq!(ran.load(Ordering::SeqCst), 2);
}

#[test]
fn stale_outputs_are_removed_only_when_unchanged_and_only_after_a_run_stored_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    run(dir.path(), CacheMode::On, &[
        put("a", &[("Sound/a.wav", "A")], &ran),
        put("gone", &[("Sound/gone.wav", "G")], &ran),
        put("edited", &[("Sound/edited.wav", "E")], &ran),
    ]);
    begin_run(dir.path()).unwrap();
    let before = snapshot_receipts(dir.path()).unwrap();
    assert!(remove_stale_outputs(dir.path(), &before).is_err(), "a run that stored nothing never removes");

    fs::write(dir.path().join("data/Sound/edited.wav"), "by hand").unwrap();
    run(dir.path(), CacheMode::On, &[put("a", &[("Sound/a.wav", "A")], &ran)]);
    let report = remove_stale_outputs(dir.path(), &before).unwrap();
    assert_eq!(report.removed, [DataPath::new("Sound/gone.wav").unwrap()]);
    assert_eq!(report.dropped, 1);
    assert!(!dir.path().join("data/Sound/gone.wav").exists());
    assert_eq!(source_vfs::read_to_string(dir.path().join("data/Sound/edited.wav")).unwrap(), "by hand");
    let rows: Vec<_> = crate::sink::load_receipts(dir.path()).unwrap().into_iter().map(|r| r.path.key()).collect();
    assert_eq!(rows, ["sound/a.wav"]);
    assert_eq!(entries(dir.path()).len(), 1, "the stale jobs left the index");
}
