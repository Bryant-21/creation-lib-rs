//! The GPU service: one thread per process that owns every GPU submission, with a queue per client.
//! Clients (BC7 encode, previs occupancy and block counting) push work items on their own bounded [`GpuQueue`]; each
//! push schedules the client's drain on the GPU thread, which takes everything queued so far, so a client can coalesce
//! items into large dispatches. Clients never touch the device from a compute worker, so device locks underneath stay
//! uncontended.

use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};

type Task = Box<dyn FnOnce() + Send>;

pub struct GpuThread {
    tx: Option<Sender<Task>>,
    handle: Option<JoinHandle<()>>,
}

impl GpuThread {
    /// The process's GPU thread, started on first use and stopped once no client holds it.
    pub fn shared() -> Arc<GpuThread> {
        static SHARED: Mutex<Weak<GpuThread>> = Mutex::new(Weak::new());
        let mut shared = SHARED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(thread) = shared.upgrade() {
            return thread;
        }
        let thread = Arc::new(Self::start());
        *shared = Arc::downgrade(&thread);
        thread
    }

    fn start() -> Self {
        let (tx, rx) = unbounded::<Task>();
        let handle = std::thread::Builder::new()
            .name("regen-gpu".to_string())
            .spawn(move || {
                for task in rx {
                    task();
                }
            })
            .expect("spawn the GPU service thread");
        Self { tx: Some(tx), handle: Some(handle) }
    }

    /// Runs `task` on the GPU thread after every task submitted before it. `Err` returns the task
    /// when the thread is gone.
    fn submit(&self, task: Task) -> Result<(), Task> {
        match &self.tx {
            Some(tx) => tx.send(task).map_err(|error| error.0),
            None => Err(task),
        }
    }
}

impl Drop for GpuThread {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

type Drain<T> = Arc<dyn Fn(&Receiver<T>) + Send + Sync>;

pub struct GpuQueue<T: Send + 'static> {
    thread: Arc<GpuThread>,
    tx: Sender<T>,
    rx: Receiver<T>,
    drain: Drain<T>,
}

impl<T: Send + 'static> GpuQueue<T> {
    /// `drain` runs on the GPU thread and should take every item it can from the receiver.
    pub fn new(thread: Arc<GpuThread>, capacity: usize, drain: impl Fn(&Receiver<T>) + Send + Sync + 'static) -> Self {
        let (tx, rx) = bounded(capacity.max(1));
        Self { thread, tx, rx, drain: Arc::new(drain) }
    }

    /// `Err(item)` when the queue is full: the caller does the work itself (the CPU fallback).
    pub fn try_push(&self, item: T) -> Result<(), T> {
        self.tx.try_send(item).map_err(|error| match error {
            TrySendError::Full(item) | TrySendError::Disconnected(item) => item,
        })?;
        self.schedule_drain();
        Ok(())
    }

    /// Waits for room instead of handing the item back, for callers whose fallback would change
    /// their output. `Err(item)` only when the queue is gone.
    pub fn push(&self, item: T) -> Result<(), T> {
        self.tx.send(item).map_err(|error| error.0)?;
        self.schedule_drain();
        Ok(())
    }

    fn schedule_drain(&self) {
        let (rx, drain) = (self.rx.clone(), Arc::clone(&self.drain));
        if let Err(task) = self.thread.submit(Box::new(move || drain(&rx))) {
            task();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_share_one_thread_and_a_drain_sees_every_queued_item() {
        let thread = GpuThread::shared();
        assert!(Arc::ptr_eq(&thread, &GpuThread::shared()));
        let (gate_tx, gate_rx) = bounded::<()>(0);
        let blocker = GpuQueue::new(Arc::clone(&thread), 1, move |rx: &Receiver<()>| {
            while rx.try_recv().is_ok() {
                gate_rx.recv().unwrap();
            }
        });
        let (out_tx, out_rx) = unbounded::<Vec<u32>>();
        let batches = GpuQueue::new(Arc::clone(&thread), 8, move |rx: &Receiver<u32>| {
            let batch: Vec<u32> = rx.try_iter().collect();
            if !batch.is_empty() {
                out_tx.send(batch).unwrap();
            }
        });
        let gpu_thread_id = std::sync::Arc::new(Mutex::new(None));
        let seen = Arc::clone(&gpu_thread_id);
        let probe = GpuQueue::new(Arc::clone(&thread), 1, move |rx: &Receiver<()>| {
            while rx.try_recv().is_ok() {
                *seen.lock().unwrap() = Some(std::thread::current().id());
            }
        });
        blocker.try_push(()).unwrap();
        for item in 0..5 {
            batches.try_push(item).unwrap();
        }
        gate_tx.send(()).unwrap();
        assert_eq!(out_rx.recv().unwrap(), vec![0, 1, 2, 3, 4], "one drain coalesced everything queued");
        probe.try_push(()).unwrap();
        while gpu_thread_id.lock().unwrap().is_none() {
            std::thread::yield_now();
        }
        assert_ne!(gpu_thread_id.lock().unwrap().unwrap(), std::thread::current().id());
    }
}
