//! The change counts `gitfold list` shows, kept by the daemon: answered at
//! once from what it worked out lately, while one pass at a time (in the
//! background, at most every `EVERY`) works them out again. A workspace's
//! count loads its base's tree, seconds on a large repository the first time
//! (the daemon keeps it), so `list` never waits on it: a workspace not counted
//! yet, or not within `FRESH`, is left out of the answer, and `list` shows `-`
//! for it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::warn;
use parking_lot::Mutex;

use crate::state::status::{self, Counts};
use crate::store::Store;

/// A pass starts no sooner than this after the last one ended: `list` polled
/// every second costs one pass every few seconds, not one each.
const EVERY: Duration = Duration::from_secs(3);

/// Counts older than this aren't told: after a while without `list`, its
/// first answer would be from then (and its `last` with it, hiding an agent
/// at work).
const FRESH: Duration = Duration::from_secs(30);

pub struct Counter {
    common_dir: PathBuf,
    store: Arc<Store>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By branch: its counts, or why it can't be counted, and when.
    counts: HashMap<String, (Result<Counts, String>, Instant)>,
    /// A pass is under way.
    counting: bool,
    /// When the last pass ended.
    counted: Option<Instant>,
}

impl Counter {
    pub fn new(common_dir: PathBuf, store: Arc<Store>) -> Arc<Counter> {
        Arc::new(Counter {
            common_dir,
            store,
            state: Mutex::default(),
        })
    }

    /// The counts worked out within `FRESH` (`status::report_line`s), a pass
    /// started if none runs and the last is older than `EVERY`.
    pub fn report(self: &Arc<Self>) -> String {
        let mut state = self.state.lock();
        if !state.counting && state.counted.is_none_or(|at| at.elapsed() >= EVERY) {
            state.counting = true;
            let counter = Arc::clone(self);
            let started = std::thread::Builder::new()
                .name("counts".into())
                .spawn(move || counter.pass());
            if let Err(e) = started {
                warn!("no thread to count changes for gitfold list: {e}");
                state.counting = false;
            }
        }
        (state.counts.iter())
            .filter(|(_, (_, at))| at.elapsed() < FRESH)
            .map(|(branch, (counts, _))| status::report_line(branch, counts))
            .collect()
    }

    /// One pass (`count`), done whatever happens in it: a panic counting one
    /// workspace (a bug) is logged, and the next pass tries again.
    fn pass(&self) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.count())).is_err() {
            warn!("counting changes for gitfold list: a pass failed (see above); retried");
        }
        let mut state = self.state.lock();
        state.counting = false;
        state.counted = Some(Instant::now());
    }

    /// Every workspace's counts, each kept as soon as known; those of
    /// workspaces gone since forgotten.
    fn count(&self) {
        let workspaces = match crate::state::list(&self.common_dir) {
            Ok(workspaces) => workspaces,
            Err(e) => {
                // What was counted stays, until too old to tell.
                warn!("counting changes for gitfold list: {e:#}");
                return;
            }
        };
        let branches: Vec<String> = workspaces.iter().map(|w| w.branch.clone()).collect();
        for workspace in workspaces {
            let counts =
                status::counts(&self.store, &workspace.state).map_err(|e| format!("{e:#}"));
            (self.state.lock().counts).insert(workspace.branch, (counts, Instant::now()));
        }
        (self.state.lock().counts).retain(|branch, _| branches.contains(branch));
    }
}
