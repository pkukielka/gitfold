//! What `gitfold list` shows of each workspace, kept by the daemon and told
//! at once (`Request::List`): whether it is open, and its change counts as
//! last worked out. A workspace's count loads its base's tree, seconds on a
//! large repository the first time (the daemon keeps it), and lists its
//! upper, so `list` never waits on it: one pass at a time works them out in
//! the background, at most every `EVERY`, started by a `list` that found one
//! missing or out of date.
//!
//! Counts are kept for good, with what tells whether they still hold (`Key`):
//! only the mount changes a workspace while mounted, and it counts each change
//! (`Workspace::writes`); one not open doesn't change at all. So a pass counts
//! again only the workspaces that changed, and `list` is told which counts are
//! out of date (`stale`), not just old.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::warn;
use parking_lot::Mutex;

use crate::fs::Workspaces;
use crate::state::status::{self, Counts, Told};
use crate::state::{BASE, Stored};
use crate::store::Store;

/// A pass starts no sooner than this after the last one ended: `list` polled
/// every second costs one pass every few seconds, not one each.
const EVERY: Duration = Duration::from_secs(3);

/// Counts this recent aren't told as out of date: those of a workspace
/// being written to always are, and a `list` polled gets them counted again
/// this often anyway.
const RECENT: Duration = Duration::from_secs(5);

/// What a workspace's counts hold for: its count of writes (`None`: not
/// open), and its stored base as written (a removal's check moves the base of
/// one not open).
type Key = (Option<u64>, Vec<u8>);

pub struct Counter {
    common_dir: PathBuf,
    store: Arc<Store>,
    workspaces: Arc<Workspaces>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By branch.
    counted: HashMap<String, Counted>,
    /// A pass is under way.
    counting: bool,
    /// When the last pass ended.
    ended: Option<Instant>,
}

struct Counted {
    /// Its counts, or why it can't be counted.
    counts: Result<Counts, String>,
    /// What they hold for, read before counting: a change meanwhile shows.
    key: Key,
    at: Instant,
}

impl Counted {
    /// Whether its counts hold for `key`: not if it couldn't be counted
    /// (tried again each pass: what was missing may be here by then).
    fn holds(&self, key: &Key) -> bool {
        self.key == *key && self.counts.is_ok()
    }
}

impl Counter {
    pub fn new(
        common_dir: PathBuf,
        store: Arc<Store>,
        workspaces: Arc<Workspaces>,
    ) -> Arc<Counter> {
        Arc::new(Counter {
            common_dir,
            store,
            workspaces,
            state: Mutex::default(),
        })
    }

    fn key(&self, workspace: &Stored) -> Key {
        let writes = (self.workspaces.get_open(&workspace.branch)).map(|ws| ws.writes());
        let base = std::fs::read(workspace.state.dir.join(BASE)).unwrap_or_default();
        (writes, base)
    }

    /// Every stored workspace as `list` shows it (`status::list_line`s), at
    /// once; a pass started if one's counts are missing or don't hold any
    /// more, none runs and the last ended `EVERY` ago.
    pub fn list(self: &Arc<Self>) -> anyhow::Result<String> {
        let workspaces = crate::state::list(&self.common_dir)?;
        let keys: Vec<Key> = workspaces.iter().map(|w| self.key(w)).collect();
        let mut state = self.state.lock();
        let mut report = String::new();
        let mut to_count = false;
        for (workspace, key) in workspaces.iter().zip(keys) {
            let counted = state.counted.get(&workspace.branch);
            to_count |= !counted.is_some_and(|c| c.holds(&key));
            let told = Told {
                open: key.0.is_some(),
                counts: counted.map(|c| c.counts.clone()),
                stale: counted.is_some_and(|c| c.key != key && c.at.elapsed() >= RECENT),
            };
            report += &status::list_line(&workspace.branch, &told);
        }
        if to_count && !state.counting && state.ended.is_none_or(|at| at.elapsed() >= EVERY) {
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
        Ok(report)
    }

    /// One pass (`count`), done whatever happens in it: a panic counting one
    /// workspace (a bug) is logged, and the next pass tries again.
    fn pass(&self) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.count())).is_err() {
            warn!("counting changes for gitfold list: a pass failed (see above); retried");
        }
        let mut state = self.state.lock();
        state.counting = false;
        state.ended = Some(Instant::now());
    }

    /// The counts of every workspace whose own don't hold, each kept as soon
    /// as known; those of workspaces gone since forgotten.
    fn count(&self) {
        let workspaces = match crate::state::list(&self.common_dir) {
            Ok(workspaces) => workspaces,
            Err(e) => {
                warn!("counting changes for gitfold list: {e:#}");
                return;
            }
        };
        let branches: Vec<String> = workspaces.iter().map(|w| w.branch.clone()).collect();
        for workspace in workspaces {
            let key = self.key(&workspace);
            let counted = self
                .state
                .lock()
                .counted
                .get(&workspace.branch)
                .map(|c| c.holds(&key));
            if counted == Some(true) {
                continue;
            }
            let counts =
                status::counts(&self.store, &workspace.state).map_err(|e| format!("{e:#}"));
            let counted = Counted {
                counts,
                key,
                at: Instant::now(),
            };
            (self.state.lock().counted).insert(workspace.branch, counted);
        }
        (self.state.lock().counted).retain(|branch, _| branches.contains(branch));
    }
}
