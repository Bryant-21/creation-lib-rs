//! Cancel, progress and fault-injection seams shared by every long operation.

use crate::error::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug)]
pub struct CancelToken(Option<Arc<AtomicBool>>);

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self(Some(Arc::default()))
    }

    pub fn cancel(&self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::cancelled())
        } else {
            Ok(())
        }
    }
}

/// `fraction` None means an indeterminate bar.
pub trait Progress: Sync {
    fn report(&self, fraction: Option<f64>, detail: &str);
}

impl<F: Fn(Option<f64>, &str) + Sync> Progress for F {
    fn report(&self, fraction: Option<f64>, detail: &str) {
        self(fraction, detail)
    }
}

/// Names are `<module>.<phase>`, e.g. `transactions.journal`; no-op in production.
pub trait Checkpoint: Sync {
    fn hit(&self, name: &str) -> Result<()>;
}

pub struct NoProgress;
impl Progress for NoProgress {
    fn report(&self, _: Option<f64>, _: &str) {}
}

pub struct NoCheckpoint;
impl Checkpoint for NoCheckpoint {
    fn hit(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

// The `None` state can never be cancelled, so sharing it across `Op::none()` calls is safe.
static NEVER: CancelToken = CancelToken(None);

pub struct Op<'a> {
    pub cancel: &'a CancelToken,
    pub progress: &'a dyn Progress,
    pub checkpoint: &'a dyn Checkpoint,
}

impl Op<'static> {
    /// Never cancelled, no progress, no-op checkpoint.
    pub fn none() -> Self {
        Self {
            cancel: &NEVER,
            progress: &NoProgress,
            checkpoint: &NoCheckpoint,
        }
    }
}

impl Op<'_> {
    pub fn check(&self) -> Result<()> {
        self.cancel.check()
    }

    pub fn report(&self, fraction: Option<f64>, detail: &str) {
        self.progress.report(fraction, detail)
    }

    pub fn hit(&self, name: &str) -> Result<()> {
        self.checkpoint.hit(name)
    }
}
