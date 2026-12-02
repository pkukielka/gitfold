//! Waits for a workspace's `layers` lock, made visible: every request to the
//! workspace takes it (shared to read, exclusive to change), each waiting
//! request holds one of the daemon's request threads, and a long hold (a base
//! move, a large removal) would otherwise show only as hung commands. A wait
//! over `SLOW` is logged (at most every `WARN_EVERY` per workspace), and
//! counted for the summary at unmount.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::{Mutex, RwLockReadGuard, RwLockWriteGuard};

use super::{Layers, Workspace};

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
