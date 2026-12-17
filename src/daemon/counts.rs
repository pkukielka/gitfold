//! What `gitfold list` shows of each workspace, kept by the daemon and told
//! at once (`Request::List`): whether it is open, when it last changed, and
//! its change counts as last worked out. A workspace's count loads its
//! base's tree, seconds on a large repository the first time (the daemon
//! keeps it), and lists its upper, so `list` never waits on it: one pass at a
//! time works them out in the background, at most every `EVERY`, started by
//! a `list` that found one missing or out of date.
//!
//! Counts are kept for good, with what tells whether they still hold (`Key`):
//! only the mount changes a workspace while mounted, and it counts each change
//! (`Workspace::writes`); one not open doesn't change at all. So a pass counts
//! again only the workspaces that changed, and `list` is told which counts are
//! from before a change (`stale`), not just old. What the key doesn't see
//! (ignore files outside the workspace) is bounded by `AGAIN`.
//!
//! When an open workspace last changed is told exactly, whatever its counts'
//! age (`Workspace::last_write`): an agent at work never looks stalled.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use log::warn;
use parking_lot::Mutex;

use crate::fs::Workspaces;
use crate::state::status::{self, Counts, Told};
use crate::state::{BASE, Stored};
use crate::store::Store;

/// A pass starts no sooner than this after the last one ended: `list` polled
/// every second costs one pass every few seconds, not one each.
const EVERY: Duration = Duration::from_secs(3);

/// Counts older than this are worked out again by the next pass whatever
/// their key says (told as they are until then, and not as stale): what the
/// key doesn't see changed, and what kept a workspace from being counted,
/// may be different by now.
const AGAIN: Duration = Duration::from_secs(30);

/// What a workspace's counts hold for: its count of writes (0 if not open:
/// one only entered since hasn't changed), and its stored base as written (a
/// removal's check moves the base of one not open).
type Key = (u64, Vec<u8>);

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
    /// Whether a pass leaves its counts as they are.
    fn holds(&self, key: &Key) -> bool {
        self.key == *key && self.at.elapsed() < AGAIN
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

    /// What the counts of `workspace` hold for now, and if it is open, when
    /// a request last changed it, if one did.
    fn key(&self, workspace: &Stored) -> (Key, Option<Option<SystemTime>>) {
        let open = self.workspaces.get_open(&workspace.branch);
        let base = std::fs::read(workspace.state.dir.join(BASE)).unwrap_or_default();
        let key = (open.as_ref().map_or(0, |ws| ws.writes()), base);
        (key, open.map(|ws| ws.last_write()))
    }

    /// Every stored workspace as `list` shows it (`status::list_line`s), at
    /// once; a pass started if one's counts are missing or don't hold any
    /// more, none runs and the last ended `EVERY` ago.
    pub fn list(self: &Arc<Self>) -> anyhow::Result<String> {
        let workspaces = crate::state::list(&self.common_dir)?;
        let keys: Vec<_> = workspaces.iter().map(|w| self.key(w)).collect();
        let mut state = self.state.lock();
        // One removed while a pass counted it may have been kept since.
        (state.counted).retain(|branch, _| workspaces.iter().any(|w| w.branch == *branch));
        let mut report = String::new();
        let mut to_count = false;
        for (workspace, (key, open)) in workspaces.iter().zip(keys) {
            let counted = state.counted.get(&workspace.branch);
            to_count |= !counted.is_some_and(|c| c.holds(&key));
            let counts = counted.map(|c| match &c.counts {
                Ok(c) => Ok([c.changed, c.deleted, c.ignored]),
                Err(why) => Err(why.clone()),
            });
            let newest = counted.and_then(|c| c.counts.as_ref().ok()?.newest);
            let told = Told {
                open: open.is_some(),
                counts,
                last: newest.max(open.flatten()),
                stale: counted.is_some_and(|c| c.key != key),
                age: counted.map_or(Duration::ZERO, |c| c.at.elapsed()),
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

    /// Forgets the counts of `branch`, removed: a workspace made for it
    /// again is another one, though its key may be the same.
    pub fn forget(&self, branch: &str) {
        self.state.lock().counted.remove(branch);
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
    /// as known (`list` forgets those of workspaces gone).
    fn count(&self) {
        let workspaces = match crate::state::list(&self.common_dir) {
            Ok(workspaces) => workspaces,
            Err(e) => {
                warn!("counting changes for gitfold list: {e:#}");
                return;
            }
        };
        for workspace in workspaces {
            let (key, _) = self.key(&workspace);
            let branch = &workspace.branch;
            if (self.state.lock().counted.get(branch)).is_some_and(|c| c.holds(&key)) {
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
    }
}
