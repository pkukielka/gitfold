//! Requests to a workspace never wait on a request thread. One that would
//! (its workspace's `layers` lock taken, a whole file to copy up) is
//! parked instead: queued on the workspace with its reply (and its data,
//! for a write), and run by a thread of the workspace's own, in order, while
//! the request thread goes on serving others. So a busy workspace (a base
//! move, a large removal, a slow disk) never holds request threads, and the
//! rest of the mount keeps answering; its parked requests are answered late,
//! not refused.
//!
//! - **Every request runs inline first** (`inline`), even with requests
//!   parked: none of them is answered yet, so overtaking them breaks no
//!   order a caller could see. One that needs no lock (the `.git` file,
//!   the task link) is answered even while the workspace is held.
//! - **Inline, it stops where it would wait** (`would_block`) for a lock
//!   longer than `PARK_AFTER` (each lock: a write may wait for two):
//!   before changing anything, it returns, and the request
//!   parks and runs again on the workspace's thread, where it may wait. (A
//!   lock held briefly, by a create or a read, is waited for: parked, the
//!   request could queue behind slow ones, a copy-up fetching its content.)
//!   A lock taken to read can't
//!   change anything, so a later one may still stop it; a lock taken to
//!   change may have changed something, so past it a lock (to read the
//!   attributes of what it made) waits, briefly.
//! - Waits for the lock (on the workspace's thread, a fork)
//!   are made visible: one over `SLOW` is logged (at most every
//!   `WARN_EVERY` per workspace), and counted for the summary at unmount.
//!
//! Parking reorders nothing that request threads running at once don't
//! already: the kernel serialises the requests whose order matters.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use fuser::Errno;
use log::{info, warn};
use parking_lot::{Mutex, RwLockReadGuard, RwLockWriteGuard};

use super::{Layers, Workspace};

/// What an inline request returns where it would wait (`would_block`):
/// never a reply, the request parks.
const WOULD_BLOCK: Errno = Errno::EAGAIN;

/// How long an inline request waits for a lock before it parks: longer
/// than a request holds one, far shorter than a base move or a copy-up.
pub(super) const PARK_AFTER: Duration = Duration::from_millis(5);

/// Where this thread's request stands (`inline`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inline {
    /// Not running a request inline: waits where it must.
    No,
    /// On a workspace's thread, running parked requests again (`park`):
    /// waits where it must; counted on their first try (`rerun`).
    Rerun,
    /// Inline, changed nothing yet: stops where it would wait.
    Fresh,
    /// Inline, past a lock taken to change: may have changed something, so
    /// a later lock waits; a copy-up, checked before any change, still stops.
    Locked,
    /// Stopped: parks.
    Parks,
}

thread_local! {
    static INLINE: Cell<Inline> = const { Cell::new(Inline::No) };
}

/// Runs request `f` inline on this request thread: where it would wait, it
/// stops instead (`parks`).
pub fn inline<T>(f: impl FnOnce() -> T) -> T {
    as_state(Inline::Fresh, f)
}

/// Runs `f` with this thread in `state`, restored after, even if `f` panics.
fn as_state<T>(state: Inline, f: impl FnOnce() -> T) -> T {
    struct Restore(Inline);
    impl Drop for Restore {
        fn drop(&mut self) {
            INLINE.set(self.0);
        }
    }
    let _restore = Restore(INLINE.replace(state));
    f()
}

/// Whether the request running inline stopped where it would wait: its
/// reply must not be sent, the request parks.
pub fn parks() -> bool {
    INLINE.get() == Inline::Parks
}

/// Whether this thread runs a parked request again: it was counted when it
/// first ran, inline (`fs::stats`).
pub fn rerun() -> bool {
    INLINE.get() == Inline::Rerun
}

/// Whether the request runs inline and may still stop (a copy-up: before
/// any change).
pub(super) fn may_park() -> bool {
    matches!(INLINE.get(), Inline::Fresh | Inline::Locked)
}

/// Stops the request running inline (see `parks`): the error it returns,
/// never replied.
pub(super) fn would_block() -> Errno {
    INLINE.set(Inline::Parks);
    WOULD_BLOCK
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
    /// The layers, shared, for a request that only reads: inline, if the
    /// lock is taken, it stops, as at any later lock (see the module).
    pub(super) fn read_or_park(&self) -> Result<RwLockReadGuard<'_, Layers>, Errno> {
        match INLINE.get() {
            Inline::Fresh => self.layers.try_read_for(PARK_AFTER).ok_or_else(would_block),
            _ => Ok(self.shared()),
        }
    }

    /// The layers, shared, for a request that changes files under it (a
    /// write): inline, if the lock is taken, it stops; past it, it waits.
    pub(super) fn shared_or_park(&self) -> Result<RwLockReadGuard<'_, Layers>, Errno> {
        match INLINE.get() {
            Inline::Fresh => {
                let layers = self
                    .layers
                    .try_read_for(PARK_AFTER)
                    .ok_or_else(would_block)?;
                INLINE.set(Inline::Locked);
                Ok(layers)
            }
            _ => Ok(self.shared()),
        }
    }

    /// The layers, exclusive (to change), for a request: as `shared_or_park`.
    pub(super) fn exclusive_or_park(&self) -> Result<RwLockWriteGuard<'_, Layers>, Errno> {
        match INLINE.get() {
            Inline::Fresh => {
                let layers = self
                    .layers
                    .try_write_for(PARK_AFTER)
                    .ok_or_else(would_block)?;
                INLINE.set(Inline::Locked);
                Ok(layers)
            }
            _ => Ok(self.exclusive()),
        }
    }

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
        Instant::now()
    }

    /// A wait that started at `started` ended.
    fn waited(&self, started: Instant) {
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

    /// Parks request `job`, to run on the workspace's thread after the ones
    /// parked before it (see the module).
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
                INLINE.set(Inline::Rerun);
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
                "workspace {}: can't start a thread for parked requests ({e}): they wait on this one",
                self.state.branch
            );
            parked.running = false;
            let jobs: Vec<_> = parked.jobs.drain(..).collect();
            drop(parked); // the jobs wait: not holding up others parking
            as_state(Inline::Rerun, || jobs.into_iter().for_each(|job| job())); // counted already
        } else {
            log::debug!("workspace {}: busy, requests parked", self.state.branch);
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
