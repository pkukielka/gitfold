//! Waits for a workspace's `layers` lock, made visible: every request to the
//! workspace takes it (shared to read, exclusive to change), each waiting
//! request holds one of the daemon's request threads, and a long hold (a base
//! move, a large removal) would otherwise show only as hung commands. A wait
//! over `SLOW` is logged (at most every `WARN_EVERY` per workspace), and
//! counted for the summary at unmount.
//!
//! And bounded: with `park_above` request threads already blocked on
//! workspaces' locks, a request to a workspace whose lock is taken is parked
//! (`admission`, `park`) instead: queued on the workspace, with its reply
//! (and its data, for a write), and run by a thread of the workspace's own
//! once that one is free, while the request thread goes on serving others. So
//! requests piling up on one busy workspace (or a few) never take every
//! request thread, and the rest of the mount keeps answering; the parked
//! requests are answered late, not refused. Parking a write reorders nothing that request threads
//! running at once don't already: the kernel serialises the requests whose
//! order matters.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::{Mutex, RwLockReadGuard, RwLockWriteGuard};

use super::{Layers, Workspace};

/// Request threads blocked on workspaces' locks now (not the threads running
/// parked requests).
static BLOCKED: AtomicUsize = AtomicUsize::new(0);

/// From this many blocked request threads on, requests are parked.
static PARK_ABOVE: AtomicUsize = AtomicUsize::new(usize::MAX);

thread_local! {
    /// The thread runs a workspace's parked requests (`park`).
    static PARKED_RUNNER: Cell<bool> = const { Cell::new(false) };
    /// The thread runs a request admitted with a place in `BLOCKED` held for
    /// it (`GitFold::admit`): its waits are counted already.
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread's waits for a lock are counted in `BLOCKED` as they
/// happen.
fn counted_here() -> bool {
    !PARKED_RUNNER.get() && !COUNTED.get()
}

/// A place in `BLOCKED` held while an admitted request runs; made only by
/// `take` (the private field), as dropping one frees a place.
pub struct Place(());

/// What to do with a request to a workspace (`Workspace::admission`).
pub enum Admission {
    /// Run it now, holding the place taken for it, if the lock is taken.
    Now(Option<Place>),
    /// Park it (`Workspace::park`).
    Park,
}

impl Place {
    /// Takes one, if fewer than `PARK_ABOVE` are taken.
    fn take() -> Option<Place> {
        let limit = PARK_ABOVE.load(Ordering::Relaxed);
        BLOCKED
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()?;
        COUNTED.set(true);
        Some(Place(()))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        COUNTED.set(false);
        BLOCKED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Parks requests once `n` request threads are blocked on workspaces' locks
/// (half the request threads: with one, every request to a busy workspace).
pub fn park_above(n: usize) {
    PARK_ABOVE.store(n, Ordering::Relaxed);
}

/// A request to run later, with its reply.
pub type Job = Box<dyn FnOnce() + Send>;

/// The requests parked on a workspace, and whether a thread runs them.
#[derive(Default)]
pub(super) struct Parked {
    jobs: VecDeque<Job>,
    running: bool,
}

/// A wait for the lock this long is logged and counted.
const SLOW: Duration = Duration::from_secs(1);

/// At most one warning per workspace this often.
const WARN_EVERY: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Waits {
    /// Requests waiting for the lock now.
    waiting: AtomicUsize,
    /// Waits over `SLOW` since mounting, and the longest, in milliseconds.
    slow: AtomicU64,
    longest_ms: AtomicU64,
    /// When a slow wait was last logged.
    warned: Mutex<Option<Instant>>,
}

impl Workspace {
    /// The layers, shared (to read).
    pub(super) fn shared(&self) -> RwLockReadGuard<'_, Layers> {
        if let Some(layers) = self.layers.try_read() {
            return layers;
        }
        let started = self.waiting();
        let layers = self.layers.read();
        self.waited(started);
        layers
    }

    /// The layers, exclusive (to change).
    pub(super) fn exclusive(&self) -> RwLockWriteGuard<'_, Layers> {
        if let Some(layers) = self.layers.try_write() {
            return layers;
        }
        let started = self.waiting();
        let layers = self.layers.write();
        self.waited(started);
        layers
    }

    fn waiting(&self) -> Instant {
        self.waits.waiting.fetch_add(1, Ordering::Relaxed);
        if counted_here() {
            BLOCKED.fetch_add(1, Ordering::Relaxed);
        }
        Instant::now()
    }

    /// A wait that started at `started` ended.
    fn waited(&self, started: Instant) {
        if counted_here() {
            BLOCKED.fetch_sub(1, Ordering::Relaxed);
        }
        let others = self.waits.waiting.fetch_sub(1, Ordering::Relaxed) - 1;
        let took = started.elapsed();
        if took < SLOW {
            return;
        }
        self.waits.slow.fetch_add(1, Ordering::Relaxed);
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        self.waits.longest_ms.fetch_max(ms, Ordering::Relaxed);
        let mut warned = self.waits.warned.lock();
        if warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
            *warned = Some(Instant::now());
            warn!(
                "workspace {}: a request waited {:.1} s for the workspace (held by a base move, a removal or a large change); {others} more waiting",
                self.state.branch,
                took.as_secs_f64()
            );
        }
    }

    /// Whether a request (which takes this workspace's lock) runs now or is
    /// parked (see the module): parked if the lock is taken and enough request
    /// threads are blocked on locks already. Decided before the request's
    /// arguments are copied for parking, which most never need.
    pub fn admission(&self) -> Admission {
        let taken = self.layers.try_read().is_none();
        if !taken || PARKED_RUNNER.get() {
            return Admission::Now(None);
        }
        // Run here if one of the places of threads allowed to block is free,
        // taken atomically (requests arrive together) and held throughout.
        match Place::take() {
            Some(place) => Admission::Now(Some(place)),
            None => Admission::Park,
        }
    }

    /// Parks request `job`, to run once the lock is free (see the module).
    pub fn park(self: &Arc<Self>, job: Job) {
        let mut parked = self.parked.lock();
        parked.jobs.push_back(job);
        if parked.running {
            return;
        }
        parked.running = true;
        let ws = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(format!("parked {}", self.state.branch))
            .spawn(move || {
                PARKED_RUNNER.set(true);
                loop {
                    let job = {
                        let mut parked = ws.parked.lock();
                        match parked.jobs.pop_front() {
                            Some(job) => job,
                            None => {
                                parked.running = false;
                                return;
                            }
                        }
                    };
                    // A request that panics fails alone (its reply, dropped,
                    // answers with an error), as on a request thread: the
                    // ones queued behind it still run.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            });
        if let Err(e) = spawned {
            // Run here then, as without parking.
            warn!(
                "workspace {}: can't start a thread for parked requests: {e}",
                self.state.branch
            );
            parked.running = false;
            let jobs: Vec<_> = parked.jobs.drain(..).collect();
            drop(parked);
            jobs.into_iter().for_each(|job| job());
        } else {
            log::debug!(
                "workspace {}: busy, requests parked ({} request threads blocked)",
                self.state.branch,
                BLOCKED.load(Ordering::Relaxed)
            );
        }
    }

    /// Logs the slow waits since mounting, if any (at unmount).
    pub(super) fn log_waits(&self) {
        let slow = self.waits.slow.load(Ordering::Relaxed);
        if slow > 0 {
            let longest = self.waits.longest_ms.load(Ordering::Relaxed) as f64 / 1000.0;
            info!(
                "workspace {}: {slow} requests waited over {} s for the workspace, the longest {longest:.1} s",
                self.state.branch,
                SLOW.as_secs()
            );
        }
    }
}
