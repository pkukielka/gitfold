//! Requests never wait on a request thread for a workspace or a view. One
//! that would (its workspace's lock taken, a whole file to copy up, a view
//! resting or being refreshed) is parked instead: queued with its reply (and
//! its data, for a write) on the workspace or view it is in (`Parked`), and
//! run by threads of that one's own (a workspace's: one, in order), while
//! the request thread goes on serving others. So
//! a busy workspace or view never holds request threads, and the rest of
//! the mount keeps answering; its parked requests are answered late, not
//! refused.
//!
//! - **Every request runs inline first** (`inline`), even with requests
//!   parked: none of them is answered yet, so overtaking them breaks no
//!   order a caller could see. One that needs no lock (a workspace's `.git`
//!   file) is answered even while its workspace is held.
//! - **Inline, it stops where it would wait** (`would_block`) for a lock
//!   longer than `PARK_AFTER` (each lock: a write may wait for two): before
//!   changing anything, it returns, and the request parks and runs again on
//!   the thread of what it is in, where it may wait. (A lock held briefly,
//!   by a create or a read, is waited for: parked, the request could queue
//!   behind slow ones, a copy-up fetching its content.) A lock taken to
//!   read can't change anything, so a later one may still stop it; past one
//!   taken to change (`locked`), it may have changed something, so a later
//!   lock (to read the attributes of what it made) waits, briefly.
//!
//! Parking reorders nothing that request threads running at once don't
//! already: the kernel serialises the requests whose order matters.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use fuser::Errno;
use log::{error, warn};
use parking_lot::Mutex;

/// What an inline request returns where it would wait (`would_block`):
/// never a reply, the request parks.
const WOULD_BLOCK: Errno = Errno::EAGAIN;

/// How long an inline request waits for a lock before it parks: longer
/// than a request holds one, far shorter than a base move or a copy-up.
pub const PARK_AFTER: Duration = Duration::from_millis(5);

/// Where this thread's request stands (`inline`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inline {
    /// Not running a request inline: waits where it must.
    No,
    /// On a thread running parked requests again (`Parked`): waits where
    /// it must; counted on their first try (`rerun`).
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

/// Whether the request runs inline and has changed nothing: any wait stops
/// it.
pub fn fresh() -> bool {
    INLINE.get() == Inline::Fresh
}

/// Whether the request runs inline and may still stop (a copy-up: before
/// any change).
pub fn may_park() -> bool {
    matches!(INLINE.get(), Inline::Fresh | Inline::Locked)
}

/// The request running inline took a lock to change: a later lock waits.
pub fn locked() {
    if fresh() {
        INLINE.set(Inline::Locked);
    }
}

/// Stops the request running inline (see `parks`): the error it returns,
/// never replied.
pub fn would_block() -> Errno {
    INLINE.set(Inline::Parks);
    WOULD_BLOCK
}

/// For a request, a lock got with `try_for` (waiting at most the time it is
/// given) or `wait`: inline, one it would wait for longer than `PARK_AFTER`
/// stops it (see the module).
pub fn lock_or_park<G>(
    try_for: impl FnOnce(Duration) -> Option<G>,
    wait: impl FnOnce() -> G,
) -> Result<G, Errno> {
    match fresh() {
        true => try_for(PARK_AFTER).ok_or_else(would_block),
        false => Ok(wait()),
    }
}

/// A request to run later, with its reply.
pub type Job = Box<dyn FnOnce() + Send>;

/// Runs `job` off the request threads: one that panics fails alone (its
/// reply, dropped, answers EIO), as on a request thread.
pub fn guarded(job: Job) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
        error!("a job off the request threads (an open, an fsync, a parked request) panicked");
    }
}

/// The requests parked on a workspace or a view, run in order by a thread
/// of its own (or a few, `with_threads`), started when the first parks, gone
/// when none is left.
/// Cloned, the same queue.
#[derive(Clone)]
pub struct Parked(Arc<Inner>);

struct Inner {
    queue: Mutex<Queue>,
    /// What it is of, for the log: `workspace main`.
    what: String,
    /// Its threads' name.
    thread: String,
    /// At most this many threads run its requests.
    threads: usize,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Threads running its requests.
    running: usize,
}

impl Parked {
    /// Run in order by one thread, named `thread` (at most 15 bytes show).
    pub fn new(what: String, thread: String) -> Parked {
        Parked::with_threads(what, thread, 1)
    }

    /// Run by up to `threads` threads: for requests whose order doesn't
    /// matter.
    pub fn with_threads(what: String, thread: String, threads: usize) -> Parked {
        Parked(Arc::new(Inner {
            queue: Mutex::default(),
            what,
            thread,
            threads,
        }))
    }

    /// Parks request `job`, to start after the ones parked before it (with
    /// one thread, to run after them).
    pub fn park(&self, job: Job) {
        let mut queue = self.0.queue.lock();
        queue.jobs.push_back(job);
        if queue.running >= self.0.threads {
            return;
        }
        queue.running += 1;
        let Err(e) = self.spawn() else {
            log::debug!("{}: busy, requests parked", self.0.what);
            return;
        };
        if queue.running > 1 {
            queue.running -= 1;
            return; // run by the threads running
        }
        warn!(
            "{}: can't start a thread for parked requests ({e}): they wait on this one",
            self.0.what
        );
        // Run here then, those parked now, still counted as running: the
        // ones parked meanwhile queue behind, for a thread started then.
        loop {
            let jobs: Vec<_> = queue.jobs.drain(..).collect();
            drop(queue); // the jobs wait: not holding up others parking
            as_state(Inline::Rerun, || jobs.into_iter().for_each(guarded)); // counted already
            queue = self.0.queue.lock();
            if queue.jobs.is_empty() {
                queue.running -= 1;
                return;
            }
            if self.spawn().is_ok() {
                return;
            }
        }
    }

    /// Starts a thread running the parked requests, counted in `running`.
    fn spawn(&self) -> std::io::Result<()> {
        let inner = Arc::clone(&self.0);
        let thread = std::thread::Builder::new().name(self.0.thread.clone());
        thread.spawn(move || as_state(Inline::Rerun, || inner.run()))?;
        Ok(())
    }
}

impl Inner {
    /// Runs the parked requests until none is left, as one of `running`.
    fn run(&self) {
        loop {
            let job = {
                let mut queue = self.queue.lock();
                match queue.jobs.pop_front() {
                    Some(job) => job,
                    None => {
                        queue.running -= 1;
                        return;
                    }
                }
            };
            guarded(job); // the ones queued behind still run
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn one_thread_runs_in_order() {
        let parked = Parked::new("test".into(), "p test".into());
        let (done, finished) = mpsc::channel();
        for i in 0..100 {
            let done = done.clone();
            parked.park(Box::new(move || {
                assert!(rerun(), "counted already: a rerun");
                done.send(i).unwrap();
            }));
        }
        let got: Vec<i32> = (0..100)
            .map(|_| finished.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(got, (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn several_threads_run_all() {
        let parked = Parked::with_threads("test".into(), "p test".into(), 4);
        let (done, finished) = mpsc::channel();
        for i in 0..100 {
            let done = done.clone();
            parked.park(Box::new(move || done.send(i).unwrap()));
        }
        let mut got: Vec<i32> = (0..100)
            .map(|_| finished.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        got.sort();
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        // Idle again: the threads went, a later park starts one.
        let (again, ran) = mpsc::channel();
        parked.park(Box::new(move || again.send(()).unwrap()));
        ran.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_panic_fails_alone() {
        let parked = Parked::new("test".into(), "p test".into());
        let (done, finished) = mpsc::channel();
        parked.park(Box::new(|| panic!("a request panics")));
        parked.park(Box::new(move || done.send(()).unwrap()));
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
