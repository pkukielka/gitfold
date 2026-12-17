//! Moving a workspace's base to its branch's new tip, invisibly.
//!
//! The base is the commit the lower layer shows. After a commit made in the
//! workspace, upper still holds every committed file and the base is the old
//! commit; left alone, upper would grow with every commit, and an external
//! branch move (reset, amend) would make `git status` compare against files the
//! view doesn't show. So a poller (`Workspace::sync`) moves the base to the
//! branch tip once git is idle.
//!
//! The view must not change while doing so: git commands chained after a commit
//! (`git commit && git status`) may run while the base moves, and the kernel
//! caches attributes for a year. A rebase from base B to N only visits the paths
//! B and N disagree on, in three steps that each leave a consistent view, also
//! across a crash:
//!
//! 1. Prepare (same view under B and N): a path visible from B's lower layer
//!    that N changes is copied up with the mtime it showed; a path absent from
//!    the view that N adds gets a whiteout, also below opaque directories where
//!    N has a directory. Made durable before step 2.
//! 2. Switch: queue the upper files N has a file at (`drops`), then persist
//!    the new base.
//! 3. Clean up (same view under N): whiteouts of paths N doesn't have, and
//!    opaque markers step 1 made unnecessary, are dropped.
//!
//! A rebase runs under the exclusive `layers` lock, which every request to
//! the workspace waits on, so it reads no file content: its cost is
//! proportional to the paths B and N disagree on.
//!
//! Upper files identical to the base (content and mode) are dropped apart,
//! outside that lock, keeping their upper mtime and ctime (`times`) so the
//! index git wrote still matches by stat: kept meanwhile, they show the same.
//! `sync` drops, in batches, the files a rebase queued (persisted in `drops`,
//! so a remount goes on where it stopped; a `git reset` across many commits
//! leaves hundreds of thousands to read) and the upper files written since its
//! last pass (git rewrites unchanged files in `stash`, `rebase --abort`).
//! Which base file each shows over is read under the shared lock; the file is
//! hashed under none, and its `stat` re-checked under the exclusive lock,
//! briefly, before it is dropped. Files changed in the last second wait for a
//! later pass. The upper directories a dropped file leaves empty go with it
//! (`prune_above`), and once per mount those left empty before
//! (`prune_empty_dirs`): the view shows the base's directory there instead.
//!
//! A base moved to the branch's own new commits (not a move gitfold made, see
//! `own_commits`) is a commit step, sent on for the conflict notices
//! (`Workspace::with_commits`, `fs::views::notices`).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use gix::ObjectId;
use gix::objs::tree::EntryKind;
use log::info;

use super::times::{Stamp, shown_mtime};
use super::write::DIR_MODE;
use super::{Layers, Workspace};
use crate::fs::views::Step;
use crate::fsutil::{not_found, set_times};
use crate::git::{self, Commit};
use crate::inode;
use crate::state::markers::Kind;
use crate::state::{ModeCheck, ancestors, join, matches_stored, parent};
use crate::store::{EMPTY_TREE, Lower, Store, TEntry};

/// Paths remembered for `drop_unchanged` while git is busy; beyond this (a
/// build writing while a rebase waits for conflict resolution, say) they are
/// forgotten, which only leaves identical files in upper.
const MAX_TOUCHED: usize = 100_000;

/// Files changed more recently than this are not dropped yet (see
/// `drop_unchanged`).
const RECENT: Duration = Duration::from_secs(1);

/// Files checked and dropped together: the exclusive lock is held to re-check
/// and remove one batch.
const DROP_BATCH: usize = 256;

/// How long one `sync` drops queued files (`drop_queued`) before going on.
const DROP_BUDGET: Duration = Duration::from_secs(2);

/// A drain of the queue still going is logged this often.
const DROP_LOG_EVERY: Duration = Duration::from_secs(30);

/// The queue of files to drop persisted at `path` (see `queue_drops`).
pub(super) fn read_drops(path: &std::path::Path) -> io::Result<Drops> {
    let queue: VecDeque<_> = match fs::read(path) {
        Ok(data) => (data.split(|b| *b == 0))
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
        Err(e) if not_found(&e) => VecDeque::new(),
        Err(e) => return Err(e),
    };
    Ok(Drops {
        in_file: queue.len(),
        queue,
        busy: false,
        dropped: 0,
        logged: None,
    })
}

/// The files a rebase left to drop (`queue_drops`), and how many entries
/// their file holds: kept together, under one lock, as the file follows the
/// queue.
pub(super) struct Drops {
    queue: VecDeque<Vec<u8>>,
    in_file: usize,
    /// A `drop_queued` runs.
    busy: bool,
    /// Files dropped since the queue was last empty, and when that was last
    /// logged (a long drain is logged as it goes).
    dropped: usize,
    logged: Option<Instant>,
}

impl Drops {
    /// Brings the file at `path` in line with the queue: removed once it is
    /// empty, rewritten once mostly entries dropped already (each costs a
    /// check after a remount).
    fn persist(&mut self, path: &std::path::Path) -> io::Result<()> {
        if self.queue.is_empty() {
            if self.in_file == 0 {
                return Ok(());
            }
            match fs::remove_file(path) {
                Err(e) if !not_found(&e) => return Err(e),
                _ => {}
            }
            self.in_file = 0;
        } else if self.in_file > 2 * self.queue.len() + DROP_BATCH {
            let mut data = Vec::new();
            for path in &self.queue {
                data.extend_from_slice(path);
                data.push(0);
            }
            crate::fsutil::write_atomic(path, &data)?;
            self.in_file = self.queue.len();
        }
        Ok(())
    }
}

/// Above this many files created by a rebase, the whole file system is synced
/// instead of each file.
const SYNCFS_ABOVE: usize = 64;

/// Children of a lower entry shown as a directory (submodules are empty).
fn children(e: Option<TEntry>) -> Option<u32> {
    let e = e?;
    match e.kind {
        EntryKind::Tree => Some(e.id),
        EntryKind::Commit => Some(EMPTY_TREE),
        _ => None,
    }
}

fn same(a: Option<TEntry>, b: Option<TEntry>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.kind == b.kind && a.id == b.id,
        _ => false,
    }
}

/// What a comparison of an upper file with a stored one saw, to tell later
/// whether the upper file changed since.
#[derive(PartialEq)]
struct Seen {
    stamp: Stamp,
    len: u64,
    mode: u32,
    ino: u64,
}

impl Seen {
    fn of(meta: &fs::Metadata) -> Seen {
        Seen {
            stamp: Stamp {
                mtime: meta.modified().unwrap_or(UNIX_EPOCH),
                ctime: inode::ctime(meta),
            },
            len: meta.len(),
            mode: meta.mode(),
            ino: meta.ino(),
        }
    }
}

/// What steps 2 and 3 act on, collected by step 1.
#[derive(Default)]
struct Plan {
    /// Upper files whose path N has a file at: to drop if identical.
    maybe_same: Vec<Vec<u8>>,
    /// Whiteouts of paths N doesn't have.
    stale_whiteouts: Vec<Vec<u8>>,
    /// Opaque markers N makes unnecessary (step 1 whited out what they hid).
    stale_opaque: Vec<Vec<u8>>,
    /// Upper files and directories step 1 created, to sync before step 2.
    created: Vec<Vec<u8>>,
    markers_changed: bool,
    copied: usize,
    whited_out: usize,
}

impl Workspace {
    /// While git is idle in the workspace: moves the base to the branch tip if it
    /// moved, drops upper files written since the last call that are identical
    /// to the base (git rewrites unchanged files in `stash`, `rebase --abort`,
    /// `checkout -- .` ...), and keeps the base pinned.
    pub fn sync(&self, store: &Store) -> Result<()> {
        self.sync_with(store, true)
    }

    /// `sync` at unmount: without fetching (a partial clone), so an unreachable
    /// or hanging remote doesn't hold up the unmount; a base whose tip isn't
    /// here stays behind, for the next mount or `remove` to catch up.
    pub fn sync_at_unmount(&self, store: &Store) -> Result<()> {
        self.log_waits();
        self.sync_with(store, false)
    }

    fn sync_with(&self, store: &Store, fetch: bool) -> Result<()> {
        if !self.git_idle() {
            self.limit_touched();
            return Ok(());
        }
        let tip = git::branch_tip(&self.state.branch)?;
        let base = self.shared().base;
        let moved = tip.id != base;
        let (own, recorded) = self.own_commits(moved);
        let rebased = if moved {
            let rebased = self.rebase(store, &tip, fetch);
            self.rebase_failed
                .store(rebased.is_err(), Ordering::Relaxed);
            if rebased.is_ok()
                && own
                && let Some(commits) = &self.commits
            {
                let branch = self.state.branch.clone();
                // The notices' thread gone (unmounting): no one to tell.
                let _ = commits.send(Step {
                    branch,
                    from: base,
                    to: tip.id,
                });
            }
            rebased
        } else {
            Ok(())
        };
        // Kept once the base is at the tip: a move retried is told apart as
        // when first seen.
        if rebased.is_ok() {
            *self.last_recorded_base.lock() = Some(recorded);
        }
        // The rebase may have fetched (a partial clone) for long: git may have
        // started meanwhile.
        if !self.git_idle() {
            self.limit_touched();
            return rebased;
        }
        let dropped = if rebased.is_ok() {
            // The queue at unmount waits for the next mount: an unmount
            // shouldn't wait on reading it.
            let unchanged = self.drop_unchanged(store);
            let queued = if fetch {
                self.drop_queued(store)
            } else {
                Ok(())
            };
            unchanged.and(queued)
        } else {
            self.limit_touched();
            Ok(())
        };
        // Retried every call until it succeeds, whatever else failed.
        let pinned = self.pin_base();
        rebased.and(dropped).and(pinned)
    }

    /// Whether a move of its branch seen now (`moved`, the tip read before)
    /// is its own commits (made in it, or a reset or amend), not a move
    /// gitfold made onto its parent (`follow`: following, `parent --set`, a
    /// landing); and where its own commits start now. Not at its first sync:
    /// what moved before is not seen moving.
    fn own_commits(&self, moved: bool) -> (bool, Option<ObjectId>) {
        let branch = &self.state.branch;
        // Read in the order that can't straddle a move: gitfold records it
        // (`gitfoldMoving`), moves the branch, records where its own commits
        // start (`refs/gitfold-base/<branch>`), then drops the record. So
        // with the tip read moved, either the record is still there, or the
        // start read after it has changed too.
        let moving = moved
            && (crate::settings::Local::read(&self.state.common_dir).moving(branch)).is_some();
        let recorded = crate::follow::recorded_base(branch);
        let own = moved && !moving && *self.last_recorded_base.lock() == Some(recorded);
        (own, recorded)
    }

    fn limit_touched(&self) {
        let mut touched = self.touched.lock();
        if touched.len() > MAX_TOUCHED {
            touched.clear();
        }
    }

    /// Points `refs/gitfold/<id>` at the base, unless it was already set to it.
    pub fn pin_base(&self) -> Result<()> {
        let base = self.shared().base;
        let mut pinned = self.pinned.lock();
        if *pinned != Some(base) {
            if git::resolve(&self.state.pin_ref()).map_or(true, |c| c.id != base) {
                self.state.pin(&base)?;
            }
            *pinned = Some(base);
        }
        Ok(())
    }

    /// Drops the touched upper files that are identical to the base.
    fn drop_unchanged(&self, store: &Store) -> Result<()> {
        let touched: Vec<_> = std::mem::take(&mut *self.touched.lock())
            .into_iter()
            .collect();
        let mut dropped = 0;
        let mut failed = Ok(());
        for batch in touched.chunks(DROP_BATCH) {
            match self.drop_identical(store, batch) {
                Ok((n, later)) => {
                    dropped += n;
                    self.touched.lock().extend(later);
                }
                // Kept for the next pass; the other batches go on.
                Err(e) => {
                    self.touched.lock().extend(batch.iter().cloned());
                    failed = Err(e);
                }
            }
        }
        if dropped > 0 {
            info!(
                "workspace {}: {dropped} unchanged files dropped",
                self.state.branch
            );
        }
        failed
    }

    /// Drops, in batches, the files a rebase queued that are identical to the
    /// base, for `DROP_BUDGET` at most; the rest wait for the next call.
    fn drop_queued(&self, store: &Store) -> Result<()> {
        // One at a time (a removal syncs too): another's batch drained while
        // this one persists the queue would be missing from the file.
        {
            let mut drops = self.drops.lock();
            if drops.busy {
                return Ok(());
            }
            drops.busy = true;
        }
        let started = Instant::now();
        let mut dropped = 0;
        let mut later = Vec::new();
        let mut failed = Ok(());
        while started.elapsed() < DROP_BUDGET && self.git_idle() {
            let batch: Vec<_> = {
                let mut drops = self.drops.lock();
                let n = drops.queue.len().min(DROP_BATCH);
                drops.queue.drain(..n).collect()
            };
            if batch.is_empty() {
                break;
            }
            match self.drop_identical(store, &batch) {
                Ok((n, recent)) => {
                    dropped += n;
                    later.extend(recent);
                }
                Err(e) => {
                    // Kept for a later call, behind the rest: a file that
                    // keeps failing doesn't hold up the others.
                    self.drops.lock().queue.extend(batch);
                    failed = Err(e);
                    break;
                }
            }
        }
        let mut drops = self.drops.lock();
        drops.queue.extend(later);
        drops.dropped += dropped;
        let left = drops.queue.len();
        if left == 0 {
            if drops.dropped > 0 {
                info!(
                    "workspace {}: queued files dropped ({} identical to the base)",
                    self.state.branch, drops.dropped
                );
            }
            drops.dropped = 0;
            drops.logged = None;
        } else if drops.logged.is_none_or(|at| at.elapsed() >= DROP_LOG_EVERY) {
            info!(
                "workspace {}: dropping queued files: {} dropped, {left} left",
                self.state.branch, drops.dropped
            );
            drops.logged = Some(Instant::now());
        }
        let persisted = drops.persist(&self.state.drops());
        drops.busy = false;
        failed.and(persisted.map_err(Into::into))
    }

    /// Queues upper files `paths` to drop once checked identical to the base
    /// (`drop_queued`), persisted. Not synced: a queue lost leaves only
    /// identical files in upper, and a path torn by a crash is checked like
    /// any other.
    fn queue_drops(&self, paths: Vec<Vec<u8>>) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut data = Vec::new();
        for path in &paths {
            data.extend_from_slice(path);
            data.push(0);
        }
        // Under the queue's lock: the file is removed with the queue empty.
        let mut drops = self.drops.lock();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.drops())?;
        io::Write::write_all(&mut file, &data)?;
        drops.in_file += paths.len();
        drops.queue.extend(paths);
        Ok(())
    }

    /// Drops those of upper files `paths` that show over a base file with
    /// their content and mode; returns how many, and those changed too
    /// recently to tell (see `RECENT`). Holds the exclusive lock only to
    /// re-check and drop.
    fn drop_identical(&self, store: &Store, paths: &[Vec<u8>]) -> Result<(usize, Vec<Vec<u8>>)> {
        // Which base file each shows over.
        let lower: Vec<_> = {
            let layers = self.shared();
            (paths.iter())
                .filter(|path| self.inside_upper(path))
                .filter_map(|path| match self.visible_lower(store, &layers, path) {
                    Some(Lower::File(file_id)) => Some((path, file_id)),
                    _ => None,
                })
                .collect()
        };
        // Read and hashed under no lock: a change meanwhile shows in the `stat`
        // re-checked below. A file changed in the last second is left for a
        // later pass: timestamps move in coarse ticks, so a write landing after
        // the hash could leave its `stat` unchanged and be dropped with the
        // file.
        let recent = SystemTime::now() - RECENT;
        let mut same = Vec::new();
        let mut later = Vec::new();
        for (path, file_id) in lower {
            if let Some(seen) = self.same_as_stored(store, path, file_id)? {
                if seen.stamp.ctime >= recent {
                    later.push(path.clone());
                } else {
                    same.push((path, file_id, seen));
                }
            }
        }
        if same.is_empty() {
            return Ok((0, later));
        }
        // Drop those still as they were when read.
        let mut layers = self.exclusive();
        let mut dropped = Vec::new();
        for (path, file_id, seen) in same {
            let unchanged = matches!(
                self.visible_lower(store, &layers, path),
                Some(Lower::File(id)) if id == file_id
            ) && self.inside_upper(path)
                && fs::symlink_metadata(self.upper_path(path))
                    .is_ok_and(|meta| Seen::of(&meta) == seen);
            if unchanged {
                layers.times.set(path, Some(seen.stamp));
                dropped.push(path.clone());
            }
        }
        // A file shows over the base's copy only as far as the markers say:
        // one removed but not yet durable (a whiteout, an opaque directory)
        // would come back after a crash and hide the copy of a file dropped.
        layers.markers.sync()?;
        layers.times.save()?;
        let removed = self.remove_upper(&dropped);
        self.prune_above(store, &mut layers, &dropped);
        // The directories' stamps, only known once they are gone: lost in a
        // crash before this, they show the stamp saved before, else a lower
        // directory's constant time.
        let saved = layers.times.save();
        self.changed();
        removed?;
        saved?;
        Ok((dropped.len(), later))
    }

    /// Removes upper directory `dir` if it only repeats the base's: empty,
    /// over a directory the base shows there (the view keeps it), not opaque
    /// (that one hides the base's entries) and with the mode gitfold gives (a
    /// `chmod` stays). It keeps showing the times it had (`times`, for the
    /// caller to save): with the constant time of a directory never changed,
    /// a listing cached before it was changed would be trusted again. The
    /// directory it was in keeps its mtime: nothing changed in the workspace
    /// (`gitfold list`'s `last`). The caller holds `layers` exclusively:
    /// nothing is created in it meanwhile. Whether it did; the caller then
    /// calls `changed` (listings name it an upper one).
    fn prune_upper_dir(&self, store: &Store, layers: &mut Layers, dir: &[u8]) -> bool {
        if dir.is_empty() || !self.over_base_dir(store, layers, dir) {
            return false;
        }
        if !self.inside_upper(dir) {
            return false;
        }
        let upper = self.upper_path(dir);
        let stamp = match fs::symlink_metadata(&upper) {
            Ok(meta) if meta.mode() & 0o7777 == DIR_MODE => Seen::of(&meta).stamp,
            _ => return false,
        };
        let above = self.upper_path(parent(dir));
        let mtime = fs::symlink_metadata(&above).and_then(|meta| meta.modified());
        // A directory or not, empty or not, is `rmdir`'s to tell.
        if fs::remove_dir(&upper).is_err() {
            return false;
        }
        layers.times.set(dir, Some(stamp));
        if let Ok(mtime) = mtime {
            let _ = set_times(&above, None, Some(mtime));
        }
        true
    }

    /// Whether every directory above `path` is a real one in upper. Below a
    /// symlink that replaced a directory (the base's entries below it aren't
    /// hidden by any marker), the path leads out of upper: to someone else's
    /// file, which a drop would remove.
    fn inside_upper(&self, path: &[u8]) -> bool {
        ancestors(path).all(|above| self.is_upper_dir(above))
    }

    /// Whether the base shows a directory at `dir` that an upper directory
    /// there merges with (it isn't opaque).
    fn over_base_dir(&self, store: &Store, layers: &Layers, dir: &[u8]) -> bool {
        let lower = self.visible_lower(store, layers, dir);
        matches!(lower, Some(Lower::Tree(_) | Lower::Gitlink))
            && !layers.markers.opaque.contains(dir)
    }

    /// Removes the upper directories above the dropped files `paths` that
    /// are left empty (`prune_upper_dir`), each after those below it: one
    /// two of the files were in goes once both of theirs did.
    fn prune_above(&self, store: &Store, layers: &mut Layers, paths: &[Vec<u8>]) {
        // In order, a directory comes before those below it.
        let dirs: BTreeSet<&[u8]> = paths.iter().flat_map(|path| ancestors(path)).collect();
        // Those something stays in: not tried (the lock is held).
        let mut holds = HashSet::new();
        for dir in dirs.into_iter().rev() {
            if holds.contains(dir) || !self.prune_upper_dir(store, layers, dir) {
                holds.insert(parent(dir));
            }
        }
    }

    /// Removes the empty directories upper holds over the base's
    /// (`prune_upper_dir`): those dropped files left before their directories
    /// went with them, and those of files removed in the workspace (they
    /// stay until the next mount). For its sync thread, once: upper is
    /// listed under no lock, then the directories go in batches, each
    /// re-checked under the exclusive one. Given up if the workspace is
    /// being removed, which waits for this thread; returns whether it was
    /// done.
    pub fn prune_empty_dirs(&self, store: &Store) -> bool {
        let mut empty = Vec::new();
        if self.empty_below(store, b"", &mut empty).is_none() {
            return false;
        }
        let mut pruned = 0;
        for batch in empty.chunks(DROP_BATCH) {
            if self.removing.load(Ordering::Acquire) {
                return false;
            }
            let mut layers = self.exclusive();
            let n = (batch.iter())
                .filter(|dir| self.prune_upper_dir(store, &mut layers, dir))
                .count();
            if n > 0 {
                self.changed();
                if let Err(e) = layers.times.save() {
                    log::warn!(
                        "workspace {}: saving the times of directories removed from upper: {e}",
                        self.state.branch
                    );
                }
            }
            pruned += n;
        }
        if pruned > 0 {
            info!(
                "workspace {}: {pruned} empty directories removed from upper",
                self.state.branch
            );
        }
        true
    }

    /// Adds to `empty` the upper directories below `dir` that merge with the
    /// base's and hold nothing but such directories, each after those below
    /// it; returns whether `dir` holds nothing else. Not into the others:
    /// what is below a directory the base lacks isn't over the base either.
    /// `None`, with `empty` incomplete: the workspace is being removed.
    fn empty_below(&self, store: &Store, dir: &[u8], empty: &mut Vec<Vec<u8>>) -> Option<bool> {
        if self.removing.load(Ordering::Acquire) {
            return None;
        }
        let Ok(entries) = fs::read_dir(self.upper_path(dir)) else {
            return Some(false);
        };
        let mut nothing_else = true;
        let mut dirs = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) if entry.file_type().is_ok_and(|t| t.is_dir()) => {
                    dirs.push(join(dir, entry.file_name().as_encoded_bytes()));
                }
                _ => nothing_else = false,
            }
        }
        // Not held while listing below: a request waiting to change the
        // workspace would hold up all the others meanwhile.
        let found = dirs.len();
        {
            let layers = self.shared();
            dirs.retain(|dir| self.over_base_dir(store, &layers, dir));
        }
        nothing_else &= dirs.len() == found;
        for dir in dirs {
            match self.empty_below(store, &dir, empty)? {
                true => empty.push(dir),
                false => nothing_else = false,
            }
        }
        Some(nothing_else)
    }

    fn remove_upper(&self, paths: &[Vec<u8>]) -> io::Result<()> {
        for path in paths {
            match fs::remove_file(self.upper_path(path)) {
                Err(e) if !not_found(&e) => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether the workspace's HEAD is on its branch and no git operation is
    /// running or stopped half-way in it.
    fn git_idle(&self) -> bool {
        self.state.git_busy().is_none()
    }

    fn rebase(&self, store: &Store, new: &Commit, fetch: bool) -> Result<()> {
        let started = Instant::now();
        let new_tree = match fetch {
            true => store.load_tree(new.tree)?,
            false => store.load_tree_local(new.tree)?,
        };
        // The load may have fetched (a partial clone) for long: if git started
        // or the branch moved meanwhile, the next sync sees to it.
        let tip = git::branch_tip(&self.state.branch)?;
        if !self.git_idle() || tip.id != new.id {
            return Ok(());
        }
        let mut layers = self.exclusive();
        let locked = Instant::now();
        let old = layers.base;
        if old == new.id {
            return Ok(());
        }
        if let Some(delay) = test_move_delay() {
            std::thread::sleep(delay);
        }
        // 1. Prepare.
        let mut plan = Plan::default();
        let old_tree = layers.base_tree;
        let prepared = self
            .prepare(
                store,
                &mut layers,
                b"",
                Some(old_tree),
                Some(new_tree),
                &mut plan,
            )
            .and_then(|()| self.prepare_opaque(store, &mut layers, new_tree, &mut plan));
        if plan.copied > 0 || plan.markers_changed {
            // Listings name entries, not layers; a copy-up turns a lower file into
            // an upper one even if a later step fails.
            self.changed();
        }
        prepared?;
        let preparing = locked.elapsed();
        if plan.markers_changed {
            layers.markers.sync()?;
        }
        // Copies an earlier, failed attempt (or a killed process) made may not be
        // synced: they are in upper now, so this attempt doesn't count them as
        // created. Costs one `syncfs` on the first rebase after mounting.
        if self.rebase_failed.load(Ordering::Relaxed) {
            sync_fs(&self.upper)?;
        } else {
            self.sync_created(&plan.created)?;
        }
        let syncing = locked.elapsed() - preparing;

        // 2. Switch. The queue before the base: entries are checked against
        // the base shown when they are dropped, whichever that is.
        let to_drop = plan.maybe_same.len();
        self.queue_drops(std::mem::take(&mut plan.maybe_same))?;
        layers.times.save()?;
        self.state.write_base(&new.id)?;
        layers.base = new.id;
        layers.base_tree = new_tree;
        // Before anything below can fail: cached listings hold the old base's files.
        self.changed();

        // 3. Clean up. Opaque markers durably: a file dropped below one (once
        // gone, `drop_identical` sees N's copy) would vanish if a crash brought
        // the marker back.
        for path in &plan.stale_opaque {
            layers.markers.set(Kind::Opaque, path, false)?;
        }
        if !plan.stale_opaque.is_empty() {
            layers.markers.sync()?;
        }
        for path in &plan.stale_whiteouts {
            layers.markers.set(Kind::Whiteout, path, false)?;
        }
        self.changed();
        info!(
            "workspace {}: base {old} -> {}: {} copied up, {} whited out, {} to drop if unchanged, {} whiteouts dropped; {:?} ({:?} locked: {:?} preparing, {:?} syncing)",
            self.state.branch,
            new.id,
            plan.copied,
            plan.whited_out,
            to_drop,
            plan.stale_whiteouts.len(),
            started.elapsed(),
            locked.elapsed(),
            preparing,
            syncing
        );
        Ok(())
    }

    /// Step 1 for directory `dir`, visible in the view with lower children
    /// `old` under the old base and `new` under the new one.
    fn prepare(
        &self,
        store: &Store,
        layers: &mut Layers,
        dir: &[u8],
        old: Option<u32>,
        new: Option<u32>,
        plan: &mut Plan,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let old_t = old.map(|t| store.tree(t));
        let new_t = new.map(|t| store.tree(t));
        // Each name once: the old tree's entries, then the new tree's other ones.
        let in_old = (old_t.iter()).flat_map(|t| t.entries().iter().map(|e| (t.name(e), Some(*e))));
        let only_new = new_t.iter().flat_map(|t| {
            (t.entries().iter())
                .map(|e| t.name(e))
                .filter(|name| old_t.as_ref().is_none_or(|o| o.find(name).is_none()))
                .map(|name| (name, None))
        });
        for (name, o) in in_old.chain(only_new) {
            let n = new_t.as_ref().and_then(|t| t.find(name).copied());
            if same(o, n) {
                continue;
            }
            let path = join(dir, name);
            let stamp = layers.times.get(&path);
            let mut stays_lower_dir = false;
            if layers.markers.whiteouts.contains(&path) {
                layers.times.set(&path, None);
                if n.is_none() {
                    plan.stale_whiteouts.push(path);
                }
                continue;
            }
            match fs::symlink_metadata(self.upper_path(&path)) {
                // A merged directory: its lower children change; an opaque one has none.
                Ok(meta) if meta.is_dir() => {
                    if !layers.markers.opaque.contains(&path) {
                        self.prepare(store, layers, &path, children(o), children(n), plan)?;
                        // Left by an attempt that failed before marking it.
                        self.opaque_over_file(layers, &path, n, plan)?;
                    }
                }
                // Upper wins under both bases.
                Ok(_) => {
                    if n.is_some_and(|n| !n.is_dir()) {
                        plan.maybe_same.push(path.clone());
                    }
                }
                // Below an upper file: hidden under both bases.
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => match o {
                    // Not in the view: keep it out.
                    None => {
                        layers.markers.set(Kind::Whiteout, &path, true)?;
                        plan.markers_changed = true;
                        plan.whited_out += 1;
                    }
                    // A lower file N changes: keep it as it shows.
                    Some(o) if !o.is_dir() => {
                        let shown = shown_mtime(stamp);
                        self.copy_file(store, &path, o.id, false, Some(shown))
                            .map_err(|e| {
                                anyhow!("copying up {}: {e:?}", String::from_utf8_lossy(&path))
                            })?;
                        plan.created.push(path.clone());
                        plan.copied += 1;
                    }
                    // A lower directory: stays one, with its children kept as they show.
                    Some(o) => {
                        // With the times it shows, if N has a directory too.
                        stays_lower_dir = children(n).is_some();
                        if children(n).is_none() {
                            // N has no directory here: an upper one.
                            self.ensure_upper_dir(&path).map_err(|e| {
                                anyhow!("creating {}: {e:?}", String::from_utf8_lossy(&path))
                            })?;
                            plan.created.push(path.clone());
                        }
                        self.prepare(store, layers, &path, children(Some(o)), children(n), plan)?;
                        // Only once its children are all up: opaque earlier, a
                        // failure would hide the rest for good.
                        self.opaque_over_file(layers, &path, n, plan)?;
                    }
                },
                Err(e) => return Err(e.into()),
            }
            // Whatever the path shows from now on, it is not a stamped lower file
            // (step 2 stamps the files it drops again). Cleared only now, so a
            // failed copy-up is retried with the time the file showed. A lower
            // directory that stays one keeps its stamp (`prune_upper_dir`).
            if !stays_lower_dir {
                layers.times.set(&path, None);
            }
        }
        Ok(())
    }

    /// Step 1 for opaque directories, which `prepare` doesn't enter (whether or
    /// not B and N differ there): where N has a directory, whiting out N's
    /// entries that upper doesn't have keeps them hidden without the marker,
    /// which step 3 then removes, so the directory's files can be compared with
    /// N's like any others from then on. Where N has nothing the marker goes
    /// too; over N's file it stays.
    fn prepare_opaque(
        &self,
        store: &Store,
        layers: &mut Layers,
        new_tree: u32,
        plan: &mut Plan,
    ) -> Result<()> {
        let opaque: Vec<Vec<u8>> = layers.markers.opaque.iter().cloned().collect();
        for path in opaque {
            // A marker left over something else than a directory (a crash in
            // `remove` before it was cleared) means nothing: drop it, and never
            // follow a symlink out of upper.
            // (Other errors fail the rebase: a transient one must not drop a live
            // marker.)
            let real_dir = |p: &[u8]| match fs::symlink_metadata(self.upper_path(p)) {
                Ok(meta) => Ok(meta.file_type().is_dir()),
                Err(e) if not_found(&e) => Ok(false),
                Err(e) => Err(e),
            };
            let mut all_dirs = real_dir(&path)?;
            for dir in ancestors(&path) {
                all_dirs = all_dirs && real_dir(dir)?;
            }
            if !all_dirs {
                plan.stale_opaque.push(path);
                continue;
            }
            let n = store.entry_at(new_tree, &path);
            let children = match n {
                Some(Lower::Tree(tree)) => Some(tree),
                Some(Lower::Gitlink) => Some(EMPTY_TREE),
                Some(Lower::File(_)) => continue,
                None => None,
            };
            if let Some(children) = children {
                // Under B nothing below shows from the lower layer (old: None).
                self.prepare(store, layers, &path, None, Some(children), plan)?;
            }
            plan.stale_opaque.push(path);
        }
        Ok(())
    }

    /// Marks upper directory `path` opaque if N has a file there, like any
    /// directory created where a lower entry was.
    fn opaque_over_file(
        &self,
        layers: &mut Layers,
        path: &[u8],
        n: Option<TEntry>,
        plan: &mut Plan,
    ) -> Result<()> {
        if n.is_some() && children(n).is_none() && layers.markers.set(Kind::Opaque, path, true)? {
            plan.markers_changed = true;
        }
        Ok(())
    }

    /// Syncs the files and directories step 1 created, and the directories
    /// holding them, so they are durable before the base that relies on them is.
    pub(super) fn sync_created(&self, created: &[Vec<u8>]) -> io::Result<()> {
        // One flush of the whole file system beats thousands of fsyncs (a 2,857-file
        // rebase: 0.40 s vs 2.26 s), though it also writes out others' data.
        if created.len() > SYNCFS_ABOVE {
            return sync_fs(&self.upper);
        }
        let mut dirs = HashSet::new();
        for path in created {
            let upper = self.upper_path(path);
            // A symlink is only its directory entry (and opening it would follow it).
            if !fs::symlink_metadata(&upper)?.file_type().is_symlink() {
                fs::File::open(&upper)?.sync_all()?;
            }
            dirs.insert(Vec::new());
            dirs.extend(ancestors(path).map(<[u8]>::to_vec));
        }
        for dir in dirs {
            fs::File::open(self.upper_path(&dir))?.sync_all()?;
        }
        Ok(())
    }

    /// If the upper file at `path` has the content and mode of stored file
    /// `file_id`, what it looked like.
    fn same_as_stored(&self, store: &Store, path: &[u8], file_id: u32) -> io::Result<Option<Seen>> {
        let Some(rec) = store.file(file_id) else {
            return Ok(None);
        };
        let upper = self.upper_path(path);
        let meta = match fs::symlink_metadata(&upper) {
            Ok(meta) => meta,
            Err(e) if not_found(&e) => return Ok(None), // dropped or replaced already
            Err(e) => return Err(e),
        };
        if let Some(delay) = test_hash_delay() {
            std::thread::sleep(delay);
        }
        match matches_stored(&upper, &meta, &rec, ModeCheck::Exact) {
            Ok(same) => Ok(same.then(|| Seen::of(&meta))),
            // Removed, or replaced by another kind, while read (no lock is
            // held): not the file seen, so not dropped.
            Err(e)
                if not_found(&e)
                    || matches!(e.raw_os_error(), Some(libc::EISDIR | libc::EINVAL)) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

/// For tests (`GITFOLD_TEST_HASH_DELAY_MS`): how long each comparison of an
/// upper file with a stored one is made to take, as a large file's would.
fn test_hash_delay() -> Option<Duration> {
    static DELAY: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| test_delay("GITFOLD_TEST_HASH_DELAY_MS"))
}

/// For tests (`GITFOLD_TEST_MOVE_DELAY_MS`): how long a base move is made to
/// hold the lock longer, as a large one would.
fn test_move_delay() -> Option<Duration> {
    static DELAY: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| test_delay("GITFOLD_TEST_MOVE_DELAY_MS"))
}

fn test_delay(var: &str) -> Option<Duration> {
    let ms = std::env::var(var).ok()?;
    Some(Duration::from_millis(ms.parse().ok()?))
}

/// Flushes the file system holding `dir`.
fn sync_fs(dir: &std::path::Path) -> io::Result<()> {
    let f = fs::File::open(dir)?;
    if unsafe { libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&f)) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
