//! Background job with progress, cooperative cancel and join on drop.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Shared {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
    finished: AtomicBool,
    message: Mutex<String>,
}

#[derive(Clone)]
pub struct JobContext(Arc<Shared>);

impl JobContext {
    pub fn report(&self, done: u64, total: u64, message: &str) {
        self.0.done.store(done, Ordering::Relaxed);
        self.0.total.store(total, Ordering::Relaxed);
        *self.0.message.lock().unwrap_or_else(|e| e.into_inner()) =
            if message.is_empty() { format!("{done}/{total}") } else { message.to_owned() };
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub fraction: f32,
    pub message: String,
}

pub fn fraction(done: u64, total: u64) -> f32 {
    done as f32 / total.max(1) as f32
}

pub struct BackgroundJob<T> {
    shared: Arc<Shared>,
    outcome: Arc<Mutex<Option<Result<T, String>>>>,
    handle: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> BackgroundJob<T> {
    /// `label` prefixes any error text ("<label> failed: ...") so a panic or `Err` names the job.
    pub fn spawn<F>(label: &str, work: F) -> Self
    where
        F: FnOnce(&JobContext) -> Result<T, String> + Send + 'static,
    {
        let shared = Arc::new(Shared::default());
        *shared.message.lock().unwrap() = "Starting...".into();
        let outcome = Arc::new(Mutex::new(None));
        let (ctx, out, label) = (JobContext(shared.clone()), outcome.clone(), label.to_owned());
        let handle = std::thread::spawn(move || {
            let result = match catch_unwind(AssertUnwindSafe(|| work(&ctx))) {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(e)) => Err(format!("{label} failed: {e}")),
                Err(payload) => Err(format!("{label} failed: panic: {}", panic_text(payload.as_ref()))),
            };
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            ctx.0.finished.store(true, Ordering::Release);
        });
        Self { shared, outcome, handle: Some(handle) }
    }
}

impl<T> BackgroundJob<T> {
    pub fn is_running(&self) -> bool {
        !self.shared.finished.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> Progress {
        let (done, total) = (self.shared.done.load(Ordering::Relaxed), self.shared.total.load(Ordering::Relaxed));
        Progress {
            fraction: fraction(done, total),
            message: self.shared.message.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }

    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    /// The outcome once finished; `None` while running or after it was taken.
    pub fn take_result(&mut self) -> Option<Result<T, String>> {
        self.outcome.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl<T> Drop for BackgroundJob<T> {
    fn drop(&mut self) {
        self.cancel();
        let Some(handle) = self.handle.take() else { return };
        let deadline = Instant::now() + JOIN_TIMEOUT;
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } // else: detach a worker that ignores cancel
    }
}

fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait<T>(job: &BackgroundJob<T>) {
        while job.is_running() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn progress_fraction_is_done_over_max_total_1() {
        assert_eq!(fraction(1, 4), 0.25);
        assert_eq!(fraction(3, 0), 3.0);
        let job = BackgroundJob::spawn("p", |c| {
            c.report(1, 4, "");
            Ok(())
        });
        wait(&job);
        assert_eq!(job.progress(), Progress { fraction: 0.25, message: "1/4".into() });
    }

    #[test]
    fn cancel_flag_is_observed() {
        let mut job = BackgroundJob::spawn("c", |c| {
            while !c.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok("stopped")
        });
        assert!(job.is_running());
        job.cancel();
        wait(&job);
        assert_eq!(job.take_result(), Some(Ok("stopped")));
        assert_eq!(job.take_result(), None);
    }

    #[test]
    fn panic_becomes_error_text_with_context() {
        let mut job = BackgroundJob::<()>::spawn("Texture upgrade", |_| panic!("boom {}", 7));
        wait(&job);
        let err = job.take_result().unwrap().unwrap_err();
        assert!(err.starts_with("Texture upgrade failed: panic: boom 7"), "{err}");
    }

    #[test]
    fn err_gets_label() {
        let mut job = BackgroundJob::<()>::spawn("job", |_| Err("bad".into()));
        wait(&job);
        assert_eq!(job.take_result(), Some(Err("job failed: bad".into())));
    }

    #[test]
    fn drop_cancels_and_joins() {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let job = BackgroundJob::spawn("d", move |c| {
            while !c.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(30));
            f.store(true, Ordering::SeqCst);
            Ok(())
        });
        drop(job);
        assert!(flag.load(Ordering::SeqCst), "worker must be joined before drop returns");
    }
}
