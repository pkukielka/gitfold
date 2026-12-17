//! Why following is paused, for each branch that follows its parent (a
//! conflict, commits pushed), kept by the daemon so `gitfold list` shows it
//! without asking git: told with the rest of `Request::List`
//! (`status::paused_line`s).
//!
//! Working it out asks git several times per branch that lacks commits of
//! its parent, so it is done as `counts` are: by one pass at a time in the
//! background, at most every `EVERY`, started by a `list`. A pass is
//! `gitfold list --paused-notes` run as a child process (`follow::run_self`):
//! it reads the settings as they are now (the daemon's own view of git's
//! are from when it mounted), a git that hangs is killed with it after
//! `TIMEOUT`, and following never waits for it. It is given the notes kept
//! and works out only those of a branch whose state changed since
//! (`follow::pause_state`); `list` shows a note only if it is of the state
//! the branch is in then, and asks git itself otherwise, so a note kept
//! too long is never shown.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::warn;
use parking_lot::Mutex;

use super::follow::run_self;
use crate::settings::Local;

/// A pass starts no sooner than this after the last one ended.
const EVERY: Duration = Duration::from_secs(3);
/// How long a pass may take before it is killed.
const TIMEOUT: Duration = Duration::from_secs(120);

pub struct Pauses {
    common_dir: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The notes kept: what the last pass wrote.
    report: String,
    /// A pass is under way.
    running: bool,
    /// When the last pass ended.
    ended: Option<Instant>,
    /// What the last pass complained of: the same isn't logged again.
    said: String,
}

impl Pauses {
    pub fn new(common_dir: PathBuf) -> Arc<Pauses> {
        Arc::new(Pauses {
            common_dir,
            state: Mutex::default(),
        })
    }

    /// The notes kept, at once; a pass started if none runs and the last
    /// ended `EVERY` ago.
    pub fn report(self: &Arc<Self>) -> String {
        let mut state = self.state.lock();
        if !state.running && state.ended.is_none_or(|at| at.elapsed() >= EVERY) {
            state.running = true;
            let pauses = Arc::clone(self);
            let started = std::thread::Builder::new()
                .name("pauses".into())
                .spawn(move || pauses.pass());
            if let Err(e) = started {
                warn!("no thread to work out why following is paused: {e}");
                state.running = false;
            }
        }
        state.report.clone()
    }

    /// One pass: the notes of the branches that follow a parent now.
    fn pass(&self) {
        let before = self.state.lock().report.clone();
        // Done whatever happens in it (a panic is a bug, or no thread to be
        // had): the next pass tries again.
        let notes = || self.notes(&before);
        let notes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(notes));
        let notes = notes.unwrap_or_else(|_| Err(anyhow::anyhow!("a pass failed (see above)")));
        let (report, said) = match notes {
            Ok((report, said)) => (Some(report), said),
            Err(e) => (None, format!("{e:#}")),
        };
        let mut state = self.state.lock();
        if let Some(report) = report {
            state.report = report;
        }
        if !said.trim().is_empty() && said != state.said {
            warn!("why following is paused: {}", said.trim_end());
        }
        state.said = said;
        state.running = false;
        state.ended = Some(Instant::now());
    }

    /// The notes now, given those kept `before`, and what was wrong.
    fn notes(&self, before: &str) -> anyhow::Result<(String, String)> {
        // Nothing built on anything: no notes, and no process for none.
        if Local::read_checked(&self.common_dir)?.parents().is_empty() {
            return Ok(Default::default());
        }
        let args = ["list", "--paused-notes"];
        let (out, err, ok) = run_self(&self.common_dir, &args, before, TIMEOUT, "")?;
        anyhow::ensure!(ok, "gitfold list --paused-notes failed: {}", err.trim_end());
        Ok((out, err))
    }
}
