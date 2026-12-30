//! `MemoryBudget`: the run's one byte semaphore. Every job acquires its estimate before it runs and releases it when
//! the permit drops. The total is fixed by config or the machine's installed RAM, never sampled from free RAM, so the
//! same inputs admit the same overlap. A request larger than the total runs alone, so an under-sized budget slows a
//! run down but never deadlocks it.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;

/// 20 GiB leaves room under the 24 GB rule.
pub const DEFAULT_MEMORY_BUDGET: u64 = 20 * GIB;

/// The default capped to three quarters of installed RAM (12 GiB on a 16 GB machine); 0 is unknown.
pub fn machine_budget(installed_ram: u64) -> u64 {
    if installed_ram == 0 { DEFAULT_MEMORY_BUDGET } else { DEFAULT_MEMORY_BUDGET.min(installed_ram / 4 * 3) }
}

fn installed_ram() -> u64 {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    system.total_memory()
}

pub struct MemoryBudget {
    total: u64,
    state: Mutex<State>,
    freed: Condvar,
}

#[derive(Default)]
struct State {
    used: u64,
    resident: u64,
    peak: u64,
    waited: Duration,
    waits: u64,
    window: BudgetWindow,
}

impl State {
    fn note_wait(&mut self, waited: Duration) {
        self.waited += waited;
        self.waits += 1;
        self.window.waited += waited;
        self.window.waits += 1;
    }
}

/// Upper bounds of [`BudgetWindow::job_seconds`] buckets; the last bucket is everything above.
pub const JOB_SECONDS_BUCKETS: [f64; 5] = [0.1, 1.0, 5.0, 20.0, 60.0];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BudgetWindow {
    pub admissions: u64,
    pub waits: u64,
    pub waited: Duration,
    pub peak_in_flight: u64,
    /// The five largest reservations, largest first.
    pub largest: [u64; 5],
    pub job_seconds: [u64; 6],
    pub slowest_job: Duration,
}

impl BudgetWindow {
    fn admit(&mut self, bytes: u64, used: u64) {
        self.admissions += 1;
        self.peak_in_flight = self.peak_in_flight.max(used);
        if let Some(slot) = self.largest.iter().position(|held| bytes > *held) {
            self.largest[slot..].rotate_right(1);
            self.largest[slot] = bytes;
        }
    }
}

/// What the budget saw, for telemetry (estimated in-flight bytes against sampled RSS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudgetStats {
    pub total: u64,
    pub peak_in_flight: u64,
    pub waited: Duration,
    pub waits: u64,
}

#[must_use = "the bytes are released when the permit drops"]
pub struct Permit<'b> {
    budget: &'b MemoryBudget,
    bytes: u64,
}

impl Permit<'_> {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Bytes a long-lived holder (the open plugin) keeps while it lives; jobs share what is left.
#[must_use = "the bytes are released when the reservation drops"]
pub struct Resident<'b> {
    budget: &'b MemoryBudget,
    bytes: u64,
}

impl Drop for Resident<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.lock();
        state.resident -= self.bytes;
        self.budget.freed.notify_all();
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.lock();
        state.used -= self.bytes;
        self.budget.freed.notify_all();
    }
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new(machine_budget(installed_ram()))
    }
}

impl MemoryBudget {
    pub fn new(total: u64) -> Self {
        Self { total: total.max(1), state: Mutex::new(State::default()), freed: Condvar::new() }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What jobs may hold now: the total less the resident bytes, never below one byte.
    fn room(&self, state: &State) -> u64 {
        self.total.saturating_sub(state.resident).max(1)
    }

    /// Charges `bytes` against the total until the reservation drops. It never waits and never blocks
    /// a job outright: a job larger than the room left still runs alone.
    pub fn hold_resident(&self, bytes: u64) -> Resident<'_> {
        self.lock().resident += bytes;
        Resident { budget: self, bytes }
    }

    /// Blocks until `bytes` fit. A request above the room is clamped to it, so it runs alone.
    pub fn acquire(&self, bytes: u64) -> Permit<'_> {
        let mut state = self.lock();
        let bytes = bytes.clamp(1, self.room(&state));
        let mut wait_started = None;
        while state.used != 0 && state.used + bytes > self.room(&state) {
            wait_started.get_or_insert_with(Instant::now);
            state = self.freed.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if let Some(started) = wait_started {
            state.note_wait(started.elapsed());
        }
        state.used += bytes;
        state.peak = state.peak.max(state.used);
        let used = state.used;
        state.window.admit(bytes, used);
        Permit { budget: self, bytes }
    }

    /// Sleeps until a permit or reservation is dropped, at most `timeout`.
    pub(crate) fn wait_for_release(&self, timeout: Duration) {
        drop(self.freed.wait_timeout(self.lock(), timeout));
    }

    pub(crate) fn note_wait(&self, waited: Duration) {
        self.lock().note_wait(waited);
    }

    /// [`MemoryBudget::acquire`] without the wait: `None` when `bytes` do not fit now.
    pub fn try_acquire(&self, bytes: u64) -> Option<Permit<'_>> {
        let mut state = self.lock();
        let bytes = bytes.clamp(1, self.room(&state));
        if state.used != 0 && state.used + bytes > self.room(&state) {
            return None;
        }
        state.used += bytes;
        state.peak = state.peak.max(state.used);
        let used = state.used;
        state.window.admit(bytes, used);
        Some(Permit { budget: self, bytes })
    }

    pub fn in_flight(&self) -> u64 {
        self.lock().used
    }

    pub fn available(&self) -> u64 {
        let state = self.lock();
        self.room(&state).saturating_sub(state.used)
    }

    pub fn note_job(&self, ran: Duration) {
        let seconds = ran.as_secs_f64();
        let bucket = JOB_SECONDS_BUCKETS.iter().position(|limit| seconds < *limit).unwrap_or(JOB_SECONDS_BUCKETS.len());
        let window = &mut self.lock().window;
        window.job_seconds[bucket] += 1;
        window.slowest_job = window.slowest_job.max(ran);
    }

    /// The window since the last call, which starts a new one. Stages run one after another on a
    /// run's budget, so a window taken around a stage is that stage's.
    pub fn take_window(&self) -> BudgetWindow {
        std::mem::take(&mut self.lock().window)
    }

    pub fn stats(&self) -> BudgetStats {
        let state = self.lock();
        BudgetStats { total: self.total, peak_in_flight: state.peak, waited: state.waited, waits: state.waits }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn in_flight_never_exceeds_the_total_and_oversized_requests_run_alone() {
        let budget = MemoryBudget::new(100);
        let live = AtomicU64::new(0);
        let peak_live = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for request in [40u64, 40, 40, 250, 10, 60, 30] {
                let (budget, live, peak_live) = (&budget, &live, &peak_live);
                scope.spawn(move || {
                    let permit = budget.acquire(request);
                    let now = live.fetch_add(permit.bytes(), Ordering::SeqCst) + permit.bytes();
                    peak_live.fetch_max(now, Ordering::SeqCst);
                    if request == 250 {
                        assert_eq!(permit.bytes(), 100, "clamped to the total");
                        assert_eq!(budget.in_flight(), 100, "an oversized request runs alone");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    live.fetch_sub(permit.bytes(), Ordering::SeqCst);
                });
            }
        });
        assert!(peak_live.load(Ordering::SeqCst) <= 100);
        let stats = budget.stats();
        assert!(stats.peak_in_flight <= 100);
        assert!(stats.waits > 0, "seven requests of 470 bytes cannot all fit in 100");
        assert_eq!(budget.in_flight(), 0);
    }

    #[test]
    fn resident_bytes_shrink_the_room_until_dropped() {
        let budget = MemoryBudget::new(100);
        let plugin = budget.hold_resident(70);
        let first = budget.acquire(20);
        assert!(budget.try_acquire(20).is_none(), "20 + 20 exceeds the 30 left beside the plugin");
        drop(first);
        assert_eq!(budget.acquire(50).bytes(), 30, "an oversized job is clamped to the room and runs alone");
        drop(plugin);
        let _a = budget.acquire(50);
        assert!(budget.try_acquire(50).is_some());
    }
}
