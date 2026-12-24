//! The process's rayon pools. Work runs on one shared pool per worker count, so a run's tracks
//! together use `workers` compute threads and nested work joins the pool it is already on.

use std::sync::{Arc, Mutex, Weak};

pub fn normalized_worker_count(workers: Option<usize>) -> usize {
    workers.filter(|workers| *workers > 0).unwrap_or(1)
}

/// The size of the pool the caller runs on; 1 outside any pool.
pub fn current_worker_count() -> usize {
    if rayon::current_thread_index().is_some() { rayon::current_num_threads() } else { 1 }
}

pub fn install<R: Send>(
    workers: Option<usize>,
    operation: impl FnOnce() -> R + Send,
) -> Result<R, rayon::ThreadPoolBuildError> {
    if rayon::current_thread_index().is_some() {
        return Ok(operation());
    }
    shared_pool(normalized_worker_count(workers)).map(|pool| pool.install(operation))
}

/// The shared pool of `workers` threads, for callers that drive `install`/`par_iter` themselves.
pub fn shared(workers: usize) -> Result<Arc<rayon::ThreadPool>, rayon::ThreadPoolBuildError> {
    shared_pool(workers.max(1))
}

/// Concurrent callers asking for the same count share one pool. A pool is dropped once idle, so a new count
/// applies on the next run of a long-lived process (the BACUP UI).
fn shared_pool(workers: usize) -> Result<Arc<rayon::ThreadPool>, rayon::ThreadPoolBuildError> {
    static POOLS: Mutex<Vec<(usize, Weak<rayon::ThreadPool>)>> = Mutex::new(Vec::new());
    let mut pools = POOLS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    pools.retain(|(_, pool)| pool.strong_count() > 0);
    if let Some(pool) = pools
        .iter()
        .find(|(count, _)| *count == workers)
        .and_then(|(_, pool)| pool.upgrade())
    {
        return Ok(pool);
    }
    let pool = Arc::new(rayon::ThreadPoolBuilder::new().num_threads(workers).build()?);
    pools.push((workers, Arc::downgrade(&pool)));
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_work_reuses_the_existing_pool() {
        let workers = install(Some(2), || {
            install(Some(8), rayon::current_num_threads).unwrap()
        })
        .unwrap();
        assert_eq!(workers, 2);
    }

    #[test]
    fn a_changed_worker_count_applies_on_the_next_run() {
        assert_eq!(install(Some(2), rayon::current_num_threads).unwrap(), 2);
        assert_eq!(install(Some(3), rayon::current_num_threads).unwrap(), 3);
        assert_eq!(install(Some(2), rayon::current_num_threads).unwrap(), 2);
    }

    #[test]
    fn concurrent_callers_with_the_same_count_share_one_pool() {
        let start = std::sync::Barrier::new(2);
        let run = || {
            start.wait();
            install(Some(1), || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                std::thread::current().id()
            })
            .unwrap()
        };
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(run);
            let right = scope.spawn(run);
            (left.join().unwrap(), right.join().unwrap())
        });
        assert_eq!(left, right, "both tracks must run on the single shared worker");
    }
}
