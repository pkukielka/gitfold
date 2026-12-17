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
//!
//! What it tells is also kept in a file (`status::kept_file`) for `list` to
//! read with nothing mounted, when no one can count for it: written after
//! each pass, and once more, marked as left in order, when the mount ends.
//! One not marked so is of a gitfold that died: its counts may all be out of
//! date, and `list` shows them as such.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use log::warn;
use parking_lot::Mutex;

use crate::fs::Workspaces;
use crate::state::Stored;
use crate::state::status::{self, Told};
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
type Key = (u64, String);

pub struct Counter {
    common_dir: PathBuf,
    store: Arc<Store>,
    workspaces: Arc<Workspaces>,
    state: Mutex<State>,
    /// Held while the kept file is written; whether it was left for good
    /// (`leave`): a pass ending after that doesn't write over it.
    left: Mutex<bool>,
}

#[derive(Default)]
struct State {
    /// By branch.
    counted: HashMap<String, Counted>,
    /// A pass is under way.
    counting: bool,
    /// When the last pass ended.
    ended: Option<Instant>,
    /// How many workspaces were removed (`forget`).
    removals: u64,
}

struct Counted {
    /// Its counts, or why it can't be counted.
    counts: Result<[usize; 3], String>,
    /// The newest time among upper's entries.
    newest: Option<SystemTime>,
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
            left: Mutex::default(),
        })
    }

    /// Mounted: what the last gitfold kept for `list` is no longer how
    /// things are left, so it goes. If this one dies before it writes its
    /// own, `list` shows no counts rather than old ones as if they held.
    pub fn mounted(&self) {
        let kept = status::kept_file(&self.common_dir);
        // For good, as it was written: not back after a power cut, beside
        // what the workspaces changed since.
        let removed = crate::fsutil::remove_if_exists(&kept);
        if let Err(e) = removed.and_then(|()| crate::fsutil::sync_parent(&kept)) {
            warn!("removing {}: {e}", kept.display());
        }
    }

    /// The mount ended: keeps what `list` is told now, as left in order.
    pub fn leave(&self) {
        self.keep(true);
    }

    /// Writes what `list` is told now to the kept file, as the mount ends
    /// (`leaving`) or while mounted; nothing once it was written leaving.
    fn keep(&self, leaving: bool) {
        let mut left = self.left.lock();
        if *left {
            return;
        }
        let kept = status::kept_file(&self.common_dir);
        let written = crate::state::list(&self.common_dir).and_then(|workspaces| {
            let (report, _) = self.told(&workspaces, &mut self.state.lock());
            let report = status::kept_text(leaving, &report);
            if leaving {
                return Ok(crate::fsutil::write_atomic(&kept, report.as_bytes())?);
            }
            // Read only if this gitfold dies, as counts that may not hold:
            // whole (renamed into place; one writer at a time, `left` held),
            // but not synced, which would hold up the agents' own writes
            // every pass. Lost to a power cut, `list` shows none.
            let tmp = kept.with_extension("tmp");
            std::fs::write(&tmp, report)?;
            Ok(std::fs::rename(&tmp, &kept)?)
        });
        // Whatever came of it: one that failed may be in place all the same
        // (only its directory not synced), and no pass writes over it.
        *left = leaving;
        if let Err(e) = written {
            warn!("keeping the counts for gitfold list unmounted: {e:#}");
        }
    }

    /// What the counts of `workspace` hold for now, and if it is open, when
    /// a request last changed it, if one did.
    fn key(&self, workspace: &Stored) -> (Key, Option<Option<SystemTime>>) {
        let open = self.workspaces.get_open(&workspace.branch);
        let base = status::base_as_written(&workspace.state);
        let key = (open.as_ref().map_or(0, |ws| ws.writes()), base);
        (key, open.map(|ws| ws.last_write()))
    }

    /// Every stored workspace as `list` shows it (`status::list_line`s), at
    /// once; a pass started if one's counts are missing or don't hold any
    /// more, none runs and the last ended `EVERY` ago.
    pub fn list(self: &Arc<Self>) -> anyhow::Result<String> {
        let workspaces = crate::state::list(&self.common_dir)?;
        let mut state = self.state.lock();
        let (report, to_count) = self.told(&workspaces, &mut state);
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

    /// What `list` is told of `workspaces`, those stored (`state` forgetting
    /// the others), and whether the counts of one are missing or don't hold
    /// any more.
    fn told(&self, workspaces: &[Stored], state: &mut State) -> (String, bool) {
        // One removed while a pass counted it may have been kept since.
        (state.counted).retain(|branch, _| workspaces.iter().any(|w| w.branch == *branch));
        let mut report = String::new();
        let mut to_count = false;
        for workspace in workspaces {
            // Read with `state` held: counts a pass keeps from here on are
            // not of an older key than this one.
            let (key, open) = self.key(workspace);
            let counted = state.counted.get(&workspace.branch);
            to_count |= !counted.is_some_and(|c| c.holds(&key));
            let told = Told {
                open: open.is_some(),
                counts: counted.map(|c| c.counts.clone()),
                last: counted.and_then(|c| c.newest).max(open.flatten()),
                stale: counted.is_some_and(|c| c.key != key),
                age: counted.map_or(Duration::ZERO, |c| c.at.elapsed()),
                base: key.1,
            };
            report += &status::list_line(&workspace.branch, &told);
        }
        (report, to_count)
    }

    /// Forgets the counts of `branch`, removed: a workspace made for it
    /// again is another one, though its key may be the same.
    pub fn forget(&self, branch: &str) {
        let mut state = self.state.lock();
        state.counted.remove(branch);
        state.removals += 1;
    }

    /// One pass (`count`, and what it found kept for `list` unmounted), done
    /// whatever happens in it: a panic counting one workspace (a bug) is
    /// logged, and the next pass tries again.
    fn pass(&self) {
        let pass = || {
            self.count();
            self.keep(false);
        };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(pass)).is_err() {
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
            let removals = {
                let state = self.state.lock();
                if (state.counted.get(&workspace.branch)).is_some_and(|c| c.holds(&key)) {
                    continue;
                }
                state.removals
            };
            // One that can't be counted: when it last changed all the same.
            let (counts, newest) = match status::counts(&self.store, &workspace.state) {
                Ok(c) => (Ok([c.changed, c.deleted, c.ignored]), c.newest),
                Err(e) => (
                    Err(format!("{e:#}")),
                    status::newest_in(&workspace.state.upper()),
                ),
            };
            let counted = Counted {
                counts,
                newest,
                key,
                at: Instant::now(),
            };
            let mut state = self.state.lock();
            // Not if one was removed meanwhile: this one perhaps, and a
            // workspace made for the branch since is another.
            if state.removals == removals {
                state.counted.insert(workspace.branch, counted);
            }
        }
    }
}
