//! Lookups that open something (a snapshot, a workspace, a view, or a
//! namespace on the way to one), run off the request threads. An open loads
//! trees (fetching what a partial clone misses: minutes, at worst), writes an
//! index, runs git; on a request thread, a few at once would stop the whole
//! mount answering.
//!
//! - **Off the request threads:** the request thread hands the lookup, with
//!   its reply, to `Opens::run` and goes on. `THREADS` take them in turn; the
//!   others queue, holding only their replies (their callers wait in the
//!   kernel).
//! - **One open per name:** lookups of a name being opened wait for that open,
//!   then queue again, each on its own (the kernel counts each reply it gets):
//!   cheap now, the name open. If the open failed, each meets its failure
//!   (a failed fetch's backoff, at once).
//! - **Threads of their own, not a rayon pool:** an open loads trees with
//!   `par_iter` holding `Workspaces::creating`; a pool thread waiting there
//!   could take up another open, which waits for that very lock.
//!
//! The same queue, with threads of its own, runs fsyncs (`Core::syncs`):
//! they wait for the disk, keyed by inode.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use log::error;
use parking_lot::{Condvar, Mutex};

use super::park::{Job, guarded};

/// Opens running at once; more queue.
pub const THREADS: usize = 16;

/// A lookup, with its reply.
pub type Lookup = Job;

pub struct Opens {
    /// None if no thread started: lookups open on the request thread.
    queue: Option<Arc<Queue>>,
}

struct Queue {
    state: Mutex<State>,
    /// A lookup queued, or `closed`.
    ready: Condvar,
}

#[derive(Default)]
struct State {
    /// For the next free thread.
    queued: VecDeque<Lookup>,
    /// The names being opened (full paths below the mount root), with the
    /// lookups waiting for each.
    waiting: HashMap<String, Vec<Lookup>>,
    /// Set when `Opens` goes: the threads end once the queue is empty.
    closed: bool,
}

impl Opens {
    /// `threads` threads named `{name}-{i}`.
    pub fn new(threads: usize, name: &str) -> Self {
        let queue = Arc::new(Queue {
            state: Mutex::default(),
            ready: Condvar::new(),
        });
        let started = (0..threads)
            .filter(|i| {
                let queue = queue.clone();
                std::thread::Builder::new()
                    .name(format!("{name}-{i}"))
                    .spawn(move || queue.serve())
                    .inspect_err(|e| error!("starting a {name} thread: {e}"))
                    .is_ok()
            })
            .count();
        if started == 0 {
            error!("no {name} threads: their work runs in place");
        }
        Opens {
            queue: (started > 0).then_some(queue),
        }
    }

    /// Runs `lookup`, which may open `name`, on an open thread; after the open
    /// of `name` running, if one is.
    pub fn run(&self, name: String, lookup: Lookup) {
        let Some(queue) = &self.queue else {
            return guarded(lookup);
        };
        let mut state = queue.state.lock();
        match state.waiting.entry(name.clone()) {
            Entry::Occupied(mut e) => return e.get_mut().push(lookup),
            Entry::Vacant(e) => e.insert(Vec::new()),
        };
        let done = queue.clone();
        state.queued.push_back(Box::new(move || {
            guarded(lookup);
            // Those that came meanwhile: first in the queue (cheap now, the
            // name open), each on its own, as one can take as long as the
            // open did if it failed.
            let mut state = done.state.lock();
            let lookups = state.waiting.remove(&name).unwrap_or_default();
            for lookup in lookups.into_iter().rev() {
                state.queued.push_front(lookup);
            }
            done.ready.notify_all();
        }));
        queue.ready.notify_one();
    }
}

impl Drop for Opens {
    fn drop(&mut self) {
        if let Some(queue) = &self.queue {
            queue.state.lock().closed = true;
            queue.ready.notify_all();
        }
    }
}

impl Queue {
    /// An open thread: runs what is queued, until closed.
    fn serve(&self) {
        let mut state = self.state.lock();
        loop {
            if let Some(lookup) = state.queued.pop_front() {
                drop(state);
                guarded(lookup);
                state = self.state.lock();
            } else if state.closed {
                return;
            } else {
                self.ready.wait(&mut state);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn lookups_of_a_name_being_opened_run_after_its_open() {
        let opens = Opens::new(THREADS, "open");
        let (go, wait) = mpsc::channel::<()>();
        let (done, finished) = mpsc::channel();
        let opened = Arc::new(AtomicUsize::new(0));
        let first = opened.clone();
        let tx = done.clone();
        opens.run(
            "x".into(),
            Box::new(move || {
                wait.recv().unwrap();
                first.fetch_add(1, Ordering::SeqCst);
                tx.send("first").unwrap();
            }),
        );
        for _ in 0..3 {
            let (opened, tx) = (opened.clone(), done.clone());
            opens.run(
                "x".into(),
                Box::new(move || {
                    // Only once the open ran (asserted below: a panic here
                    // would be caught).
                    let after = ["before", "after"][opened.load(Ordering::SeqCst)];
                    tx.send(after).unwrap();
                }),
            );
        }
        // Another name doesn't wait for it.
        let tx = done.clone();
        opens.run("y".into(), Box::new(move || tx.send("other").unwrap()));
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(5)).unwrap(),
            "other"
        );
        go.send(()).unwrap();
        let mut rest: Vec<_> = (0..4)
            .map(|_| finished.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        rest.sort_unstable();
        assert_eq!(rest, ["after", "after", "after", "first"]);
        // A name is taken off once its lookup returned, a moment after that
        // told its result here (`y`'s thread may not have run since).
        let queue = opens.queue.as_ref().unwrap();
        let emptied = (0..500).any(|_| {
            let empty = queue.state.lock().waiting.is_empty();
            if !empty {
                std::thread::sleep(Duration::from_millis(10));
            }
            empty
        });
        assert!(emptied);
    }

    #[test]
    fn a_panicking_lookup_lets_the_others_run() {
        let opens = Opens::new(THREADS, "open");
        let (done, finished) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        opens.run(
            "x".into(),
            Box::new(move || {
                wait.recv().unwrap();
                panic!("open");
            }),
        );
        opens.run("x".into(), Box::new(move || done.send(()).unwrap()));
        go.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
