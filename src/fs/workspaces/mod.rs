//! Resolution of every name below the mount root (handing `@<rev>` to
//! `snapshots`), and the registry of writable branch workspaces
//! (`<mount>/<branch>`) and namespace directories for names containing `/`
//! (`<mount>/feature/` for branch `feature/x`, `<mount>/@origin/` for rev
//! `origin/main`).
//!
//! Git forbids `feature` and `feature/x` coexisting as branches, so at most one
//! prefix of a path can be a branch: walking components, the first that is a
//! branch is the workspace, the ones before it are namespaces. For revs the
//! namespace reading wins over git's shorthand (`origin` for `origin/HEAD`), or
//! `origin/main` would be unreachable; `origin/HEAD` is then `@origin/HEAD`.
//!
//! - `busy`: busy marks, keeping a branch from being opened, removed or
//!   worked on while a request works on it.
//! - `requests`: the control requests served on workspaces (forks, applying
//!   prewarm and read-tracking settings).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

mod busy;
mod requests;

use fuser::Errno;
use log::{error, info, warn};
use parking_lot::{Mutex, RwLock};

use super::shared;
use super::snapshots::Snapshots;
use super::snapshots::load_failed;
use super::views::{Kind, Step, Views};
use super::workspace::Workspace;
use crate::git;
use crate::git::index::{IndexWriter, StatInfo};
use crate::git::promisor;
use crate::git::{untracked, worktree};
use crate::inode;
use crate::prewarm::{self, Prewarm, Spawned};
use crate::refusal::Refusal;
use crate::settings;
use crate::state::StateDir;
use crate::store::Store;
use busy::{Mark, Marks, busy_error, unmark};

/// What a slot holds, for the inodes in it (`Workspaces::get`).
pub enum Slot {
    Workspace(Arc<Workspace>),
    /// A namespace directory, with its full path (e.g. `feature`).
    Namespace(String),
}

/// What is registered in a slot.
enum Registered {
    Workspace(Arc<Workspace>),
    /// A directory holding the next component of longer names, e.g. `feature`
    /// or `@origin`.
    Namespace,
    /// A workspace being removed (`Workspaces::remove`): its inodes answer
    /// EBUSY, which the kernel doesn't cache, unlike ENOENT (a negative entry
    /// for a file that exists, if the removal is refused). Forgets still reach
    /// it.
    Removing(Arc<Workspace>),
    /// A removed workspace: its slot (so its inodes) is never reused, and its
    /// inodes the kernel still holds answer ENOENT.
    Removed,
}

pub struct Workspaces {
    common_dir: PathBuf,
    mount_point: PathBuf,
    stat: StatInfo,
    prewarm: Prewarm,
    prewarm_threads: usize,
    /// Whether workspaces record reads unless their branch says (`reads`).
    track_reads: bool,
    /// Workspace files unchanged from their base have shared inodes
    /// (`fs::shared`): a new index records those.
    share_inodes: bool,
    /// Indexed by slot; (full path below the mount root, entry).
    list: RwLock<Vec<(String, Registered)>>,
    by_path: Mutex<HashMap<String, u32>>,
    /// Serializes workspace creation.
    creating: Mutex<()>,
    /// Serializes namespace creation: not `creating`, which an open holds for
    /// long. A path is never both (git refuses a branch `a` beside `a/b`).
    naming: Mutex<()>,
    /// Branches whose workspace is being removed, checked while closed, or
    /// worked on by a request (`mark_busy`): not opened, removed or worked on
    /// again meanwhile.
    busy: Mutex<HashMap<String, Marks>>,
    /// Taken shared by requests that may take long (copying a workspace)
    /// while they work, exclusively by `close_requests` at unmount, which waits
    /// for them: a fork cut off half-way would leave a workspace without its
    /// branch.
    requests: RwLock<bool>,
    /// Bumped whenever an entry is added, invalidating cached namespace listings.
    mtime: Mutex<SystemTime>,
    /// Where workspaces hand their branches' commit steps (`set_commits`).
    commits: OnceLock<mpsc::Sender<Step>>,
}

impl Workspaces {
    pub fn new(
        common_dir: PathBuf,
        mount_point: PathBuf,
        stat: StatInfo,
        prewarm: Prewarm,
        prewarm_threads: usize,
        track_reads: bool,
        share_inodes: bool,
    ) -> Self {
        Workspaces {
            common_dir,
            mount_point,
            stat,
            prewarm,
            prewarm_threads,
            track_reads,
            share_inodes,
            list: RwLock::new(Vec::new()),
            by_path: Mutex::new(HashMap::new()),
            creating: Mutex::new(()),
            naming: Mutex::new(()),
            busy: Mutex::new(HashMap::new()),
            requests: RwLock::new(false),
            mtime: Mutex::new(SystemTime::now()),
            commits: OnceLock::new(),
        }
    }

    /// Sends the commit steps of the branches of workspaces opened from now on
    /// (`Workspace::with_commits`) to `to` (once: the first one given stays).
    pub fn set_commits(&self, to: mpsc::Sender<Step>) {
        let _ = self.commits.set(to);
    }

    /// How many workspaces and namespace directories were added; only grows
    /// (removed ones keep their slot).
    pub fn len(&self) -> usize {
        self.list.read().len()
    }

    pub fn mtime(&self) -> SystemTime {
        *self.mtime.lock()
    }

    /// What `slot` holds: a workspace, or a namespace directory.
    pub fn get(&self, slot: u32) -> Result<Slot, Errno> {
        let list = self.list.read();
        let (path, entry) = list.get(slot as usize).ok_or(Errno::ENOENT)?;
        Ok(match entry {
            Registered::Workspace(ws) => Slot::Workspace(ws.clone()),
            Registered::Namespace => Slot::Namespace(path.clone()),
            Registered::Removing(_) => return Err(Errno::EBUSY),
            Registered::Removed => return Err(Errno::ENOENT),
        })
    }

    /// Brings every open workspace's base up to the branch tip (see
    /// `Workspace::sync`), so the state left behind at unmount is current.
    pub fn sync_all(&self, store: &Store) {
        let list = self.list.read();
        for (path, entry) in list.iter() {
            if let Registered::Workspace(ws) = entry
                && let Err(e) = ws.sync_at_unmount(store)
            {
                match e.chain().any(|c| c.is::<git::Missing>()) {
                    true => {
                        info!("workspace {path}: base left behind the branch tip at unmount: {e:#}")
                    }
                    false => warn!(
                        "workspace {path}: moving the base to the branch tip at unmount: {e:#}"
                    ),
                }
            }
        }
    }

    /// The root and every namespace directory, the root first (it is what
    /// gets listed right after opening something): the listings a new name
    /// changes.
    pub fn names_dirs(&self) -> Vec<u64> {
        let mut dirs = vec![inode::ROOT];
        dirs.extend(self.namespace_inodes());
        dirs
    }

    /// Inodes of the namespace directories.
    pub fn namespace_inodes(&self) -> Vec<u64> {
        let list = self.list.read();
        (list.iter().enumerate())
            .filter(|(_, (_, entry))| matches!(entry, Registered::Namespace))
            .map(|(slot, _)| inode::ws(slot as u32, 0))
            .collect()
    }

    pub fn is_namespace(&self, slot: u32) -> bool {
        matches!(
            self.list.read().get(slot as usize),
            Some((_, Registered::Namespace))
        )
    }

    /// (inode, last component) of the entries directly below `prefix` ("" for
    /// the root).
    pub fn children(&self, prefix: &str) -> Vec<(u64, Vec<u8>)> {
        let list = self.list.read();
        (list.iter().enumerate())
            .filter(|(_, (_, entry))| {
                !matches!(entry, Registered::Removing(_) | Registered::Removed)
            })
            .filter_map(|(slot, (path, _))| {
                let rest = super::child_name(prefix, path.as_bytes())?;
                Some((inode::ws(slot as u32, 0), rest.to_vec()))
            })
            .collect()
    }

    fn add(&self, path: &str, entry: Registered) -> u32 {
        let mut list = self.list.write();
        list.push((path.to_string(), entry));
        let slot = (list.len() - 1) as u32;
        self.by_path.lock().insert(path.to_string(), slot);
        *self.mtime.lock() = SystemTime::now();
        slot
    }

    /// The workspace of `branch`, opened if it isn't yet, but not walked
    /// (`prewarm`): for an `@live` view, which reads only what changed. `None`
    /// if it was never opened (nothing stored), or is being removed; whether
    /// it was opened now.
    pub fn open_quietly(
        &self,
        store: &Arc<Store>,
        branch: &str,
    ) -> Result<Option<(Arc<Workspace>, bool)>, Errno> {
        if let Some(ws) = self.get_open(branch) {
            return Ok(Some((ws, false)));
        }
        if !StateDir::of(&self.common_dir, branch).opened() {
            return Ok(None);
        }
        self.refuse_open(branch)?;
        self.preload(store, branch)?;
        self.open_workspace(store, branch, false)?;
        Ok(self.get_open(branch).map(|ws| (ws, true)))
    }

    /// Walks `name` below the mount (a view, see `prewarm`) in the mount's
    /// mode.
    pub fn walk(&self, name: &str) {
        prewarm::spawn(
            self.mount_point.join(name),
            None,
            self.prewarm,
            self.prewarm_threads,
        );
    }

    /// Walks the workspace of `branch` (see `prewarm`), in its own mode if set,
    /// if it is open. `--prewarm none` for the mount wins over a branch's mode.
    pub fn prewarm(&self, branch: &str) {
        if self.prewarm == Prewarm::None || self.get_open(branch).is_none() {
            return;
        }
        self.spawn_walk(branch, self.branch_mode(branch));
    }

    /// Walks the workspace of `branch` in `mode`, then fills its untracked
    /// cache (`prewarm::spawn`).
    pub(super) fn spawn_walk(&self, branch: &str, mode: Prewarm) -> Spawned {
        let admin = StateDir::of(&self.common_dir, branch).admin;
        let path = self.mount_point.join(branch);
        prewarm::spawn(path, Some(admin), mode, self.prewarm_threads)
    }

    /// The prewarm mode of the workspace of `branch`: its own if set, else the
    /// mount's.
    fn branch_mode(&self, branch: &str) -> Prewarm {
        let local = settings::Local::read(&self.common_dir);
        local.prewarm(branch).unwrap_or(self.prewarm)
    }

    /// Whether the workspace of `branch` records reads: its own setting if
    /// set, else the mount's.
    fn tracks_reads(&self, branch: &str) -> bool {
        let local = settings::Local::read(&self.common_dir);
        local.track_reads(branch).unwrap_or(self.track_reads)
    }

    /// The open workspace of `branch`.
    pub fn get_open(&self, branch: &str) -> Option<Arc<Workspace>> {
        let slot = *self.by_path.lock().get(branch)?;
        match &self.list.read()[slot as usize].1 {
            Registered::Workspace(ws) => Some(ws.clone()),
            _ => None,
        }
    }

    /// The workspace in `slot`, also while being removed: for forgets, which
    /// must not be lost if the removal is refused.
    pub fn get_for_forget(&self, slot: u32) -> Option<Arc<Workspace>> {
        match &self.list.read().get(slot as usize)?.1 {
            Registered::Workspace(ws) | Registered::Removing(ws) => Some(ws.clone()),
            _ => None,
        }
    }

    /// The inode of the directory holding `path` (the root or a namespace),
    /// and `path`'s last component.
    pub fn parent_and_leaf<'a>(&self, path: &'a str) -> (u64, &'a str) {
        let Some((parent, leaf)) = path.rsplit_once('/') else {
            return (inode::ROOT, path);
        };
        let slot = self.by_path.lock().get(parent).copied();
        (slot.map_or(inode::ROOT, |slot| inode::ws(slot, 0)), leaf)
    }

    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    /// Removes the workspace of `branch` if `remove` succeeds: `remove(open)`
    /// deletes its stored state, given the workspace if it is open. An open one
    /// is taken out first, so no request reaches it (requests in flight finish
    /// first, and its sync thread stops), then `refuse_if_used()` may refuse,
    /// and it is put back if either fails. Meanwhile lookups of `branch` answer
    /// EBUSY, so it isn't opened again. Returns `remove`'s result and whether
    /// it was open.
    pub fn remove<T>(
        &self,
        branch: &str,
        refuse_if_used: impl FnOnce() -> anyhow::Result<()>,
        remove: impl FnOnce(Option<&Workspace>) -> anyhow::Result<T>,
    ) -> anyhow::Result<(T, bool)> {
        let taken = self.take(branch)?;
        let ws = taken.as_ref().map(|(_, ws)| ws);
        let result = match ws {
            Some(ws) => settle(branch, ws, refuse_if_used),
            None => Ok(()),
        }
        .and_then(|()| remove(ws.map(|ws| &**ws)));
        let _creating = self.creating.lock();
        unmark(&self.busy, branch, Mark::Exclusive);
        let open = taken.is_some();
        if let Some((slot, ws)) = taken {
            let entry = &mut self.list.write()[slot as usize].1;
            if result.is_ok() {
                *entry = Registered::Removed;
            } else {
                ws.removing.store(false, Ordering::Release);
                *entry = Registered::Workspace(ws);
                self.by_path.lock().insert(branch.to_string(), slot);
            }
            // Listings without it (taken out) or with it (removed) are stale.
            *self.mtime.lock() = SystemTime::now();
        }
        result.map(|t| (t, open))
    }

    /// Marks `branch` as being removed, and takes its workspace out of the
    /// registry if open.
    fn take(&self, branch: &str) -> anyhow::Result<Option<(u32, Arc<Workspace>)>> {
        let _creating = self.creating.lock();
        if !self.try_mark(branch, Mark::Exclusive) {
            return Err(busy_error(branch));
        }
        let Some(slot) = self.by_path.lock().get(branch).copied() else {
            return Ok(None);
        };
        let entry = &mut self.list.write()[slot as usize].1;
        let ws = match std::mem::replace(entry, Registered::Removed) {
            Registered::Workspace(ws) => {
                *entry = Registered::Removing(ws.clone());
                ws
            }
            other => {
                *entry = other;
                unmark(&self.busy, branch, Mark::Exclusive);
                return Err(Refusal::NotFound.error(format!(
                    "{branch} is a namespace directory, not a workspace"
                )));
            }
        };
        self.by_path.lock().remove(branch);
        ws.removing.store(true, Ordering::Release);
        Ok(Some((slot, ws)))
    }

    /// Resolves a name below the mount root (`path` has no leading `/`; names
    /// in namespaces are full paths, like `feature/x` or `@origin/main`).
    /// Without `open`, `WOULD_OPEN` where it would open something (load
    /// trees, fetch, run git): what is open (a view resting woken, as any
    /// request in it), a namespace and a name of no branch are resolved still.
    pub fn resolve(
        &self,
        store: &Arc<Store>,
        snapshots: &Snapshots,
        views: &Views,
        path: &str,
        open: bool,
    ) -> Result<u64, Errno> {
        if let Some(&slot) = self.by_path.lock().get(path) {
            return Ok(inode::ws(slot, 0));
        }
        // Reserved under `@`: the views (a branch named so is
        // `@refs/heads/committed`).
        let kinds = [Kind::Committed, Kind::Live];
        if (path.strip_prefix('@')).is_some_and(|n| kinds.iter().any(|k| k.name() == n)) {
            return Ok(self.namespace(path));
        }
        let view = kinds.into_iter().find_map(|kind| {
            let branch = path.strip_prefix('@')?.strip_prefix(kind.name())?;
            Some((branch.strip_prefix('/')?, kind))
        });
        if let Some((branch, kind)) = view {
            if let Some(ino) = views.existing(path) {
                return Ok(ino);
            }
            return self.branch_or_namespace(path, branch, || {
                if !open {
                    return Err(WOULD_OPEN);
                }
                // Its root is listed there (a resting view forgets it there).
                let parent = self.namespace(path.rsplit_once('/').expect("below @").0);
                views.open(path, branch, kind, parent)
            });
        }
        if let Some(spec) = path.strip_prefix('@') {
            if let Some(ino) = snapshots.existing(path.as_bytes()) {
                return Ok(ino);
            }
            // A full name too: `@refs/heads/x` (how a branch named `committed` or
            // `live` is reached).
            let prefixes = ["refs/heads/", "refs/remotes/", "refs/tags/", "refs/", ""]
                .map(|base| format!("{base}{spec}/"));
            if git::any_ref_under(&prefixes) {
                return Ok(self.namespace(path));
            }
            // Resolving a rev runs git, and may fetch.
            if !open {
                return Err(WOULD_OPEN);
            }
            let writing = || self.writing(&format!("snapshot {path}"));
            return snapshots.resolve(store, path.as_bytes(), writing);
        }
        self.branch_or_namespace(path, path, || {
            if !open {
                return Err(WOULD_OPEN);
            }
            // Cheap refusals first: before loading (and fetching) its trees.
            self.refuse_open(path)?;
            let started = Instant::now();
            let (trees_before, sizes_before) = (git::TREE_READS.so_far(), git::SIZE_READS.so_far());
            self.preload(store, path)?;
            let loaded = started.elapsed();
            let (trees, tree_time) = git::TREE_READS.since(trees_before);
            let (sizes, size_time) = git::SIZE_READS.since(sizes_before);
            let ino = self.open_workspace(store, path, true)?;
            let total = started.elapsed();
            // The reads of every load running meanwhile, other opens' too.
            info!(
                "workspace {path}: opened in {:.1} s: its trees loaded in {:.1} s ({trees} tree objects read in {:.1} s, {sizes} file sizes in {:.1} s, summed over the threads reading), the rest {:.1} s",
                total.as_secs_f64(),
                loaded.as_secs_f64(),
                tree_time.as_secs_f64(),
                size_time.as_secs_f64(),
                (total - loaded).as_secs_f64(),
            );
            Ok(ino)
        })
    }

    /// `open()` if `branch` (named `path` below the mount root) is a branch,
    /// else a namespace directory if branches are below it, else ENOENT.
    fn branch_or_namespace(
        &self,
        path: &str,
        branch: &str,
        open: impl FnOnce() -> Result<u64, Errno>,
    ) -> Result<u64, Errno> {
        // Git forbids ref components starting with `.`; this skips the ref lookups
        // for the `.git`, `.ignore`, ... probes tools send to every directory.
        if branch.split('/').any(|c| c.starts_with('.')) {
            return Err(Errno::ENOENT);
        }
        if git::branch_exists(branch) {
            return open();
        }
        if git::any_ref_under(&[format!("refs/heads/{branch}/")]) {
            return Ok(self.namespace(path));
        }
        Err(Errno::ENOENT)
    }

    fn namespace(&self, path: &str) -> u64 {
        let _naming = self.naming.lock();
        if let Some(&slot) = self.by_path.lock().get(path) {
            return inode::ws(slot, 0);
        }
        inode::ws(self.add(path, Registered::Namespace), 0)
    }

    /// The branch's checkout elsewhere, if any (see `worktree::checked_out`).
    fn checked_out_elsewhere(&self, branch: &str, own_admin: &Path) -> Option<String> {
        worktree::checked_out(&self.common_dir, branch, Some(own_admin))
    }

    /// Loads the trees opening the workspace of `branch` needs (its tip and, if
    /// it resumes, its stored base), before `open_workspace` takes the creation
    /// lock: a partial clone fetches what is missing, which can take long.
    /// Failing here leaves no state behind.
    fn preload(&self, store: &Store, branch: &str) -> Result<(), Errno> {
        let state = StateDir::of(&self.common_dir, branch);
        let load = |commit: &git::Commit| {
            store
                .load_tree(commit.tree)
                .map_err(|e| load_failed(&format!("loading workspace {branch}"), e))
        };
        let tip = git::branch_tip(branch).ok();
        match state.read_base().ok() {
            // Resuming needs only the base: the sync thread moves it to the tip,
            // fetching then if it can't now.
            Some(base) => {
                load(&base)?;
                // Fetched now if it can be; if not, the sync thread tries again.
                if let Some(tip) = tip
                    && let Err(e) = store.load_tree(tip.tree)
                {
                    load_failed(&format!("loading workspace {branch}'s tip"), e);
                }
            }
            None => {
                if let Some(tip) = tip {
                    load(&tip)?;
                }
            }
        }
        Ok(())
    }

    /// EBUSY if the workspace of `branch` can't be opened now: it is being
    /// removed, or the branch is checked out elsewhere (git allows one checkout
    /// per branch).
    fn refuse_open(&self, branch: &str) -> Result<(), Errno> {
        self.wait_for_readers(branch, Instant::now())?;
        let admin = StateDir::of(&self.common_dir, branch).admin;
        if let Some(other) = self.checked_out_elsewhere(branch, &admin) {
            warn!(
                "branch {branch} is already checked out in {other}; create another branch from it"
            );
            return Err(Errno::EBUSY);
        }
        Ok(())
    }

    /// Opens the workspace of `branch`, walking it (`prewarm`) if `walk`.
    fn open_workspace(&self, store: &Arc<Store>, branch: &str, walk: bool) -> Result<u64, Errno> {
        // Never waits for readers while holding `creating`: a copy marks its
        // source a reader, and every open, removal and request needs `creating`.
        let started = Instant::now();
        let state = StateDir::of(&self.common_dir, branch);
        let admin = state.admin.clone();
        // The tip, a new workspace's base, and the index's if the registration
        // is (re)created. `preload` loaded it, unless the branch moved since:
        // then it is loaded (fetched) here, without `creating`, which every
        // open needs, nor the guard unmounting waits for, and looked at again.
        // If that fails, a new workspace fails (its base is missing), and an
        // index is written from the base's tree, as in backoff.
        let mut loaded = None;
        let (_writing, _creating, tip) = loop {
            let writing = self.writing(&format!("workspace {branch}"))?;
            let creating = self.creating.lock();
            if let Some(&slot) = self.by_path.lock().get(branch) {
                return Ok(inode::ws(slot, 0));
            }
            if self.busy.lock().get(branch).is_some_and(|m| m.readers > 0) {
                drop((creating, writing));
                self.wait_for_readers(branch, started)?;
                continue;
            }
            let needs_tip = !state.opened() || !worktree::is_registered(&admin);
            let tip = needs_tip.then(|| git::branch_tip(branch));
            if let Some(Ok(tip)) = &tip
                && loaded != Some(tip.tree)
                && store.load_tree_local(tip.tree).is_err()
            {
                drop((creating, writing));
                loaded = Some(tip.tree);
                if let Err(e) = store.load_tree(tip.tree) {
                    load_failed(&format!("loading workspace {branch}'s tip"), e);
                }
                continue;
            }
            break (writing, creating, tip);
        };
        self.refuse_open(branch)?;
        let fail = |what: &str, e: anyhow::Error| {
            load_failed(&format!("{what} for workspace {branch}"), e)
        };
        // The tip the loop looked at, not read again: the branch could have
        // moved to a tree not loaded, fetched then under `creating`.
        let new_base = match state.opened() {
            true => None,
            false => {
                let tip = tip.unwrap_or_else(|| git::branch_tip(branch));
                Some(tip.map_err(|e| fail("resolving", e))?)
            }
        };
        let created = new_base.is_some();
        let path = self.mount_point.join(branch);
        let ws = Workspace::open(store, state, new_base)
            .map_err(|e| fail("opening", e))?
            .with_task_folder(store)
            .with_commits(self.commits.get().cloned());
        if let Err(e) = ws.track_reads(self.tracks_reads(branch)) {
            warn!("workspace {branch}: not recording reads: {e:#}");
        }
        let (base, base_tree) = ws.base();
        // Nothing else keeps the base reachable once the branch moves on (amend,
        // rebase, reset): without the ref, `git gc` could prune it.
        ws.pin_base().map_err(|e| fail("pinning base", e))?;
        // Written only when the registration is (re)created. It must describe what
        // HEAD points at, the branch tip: that is the base for a new workspace,
        // and if the registration was deleted after commits made here, the tip's
        // files are the ones upper holds (the old base would show them as changed).
        let moved = worktree::register_branch(&admin, branch, &path.join(".git"), |index| {
            // Read again: the branch may have moved since it was loaded above
            // (the tree is then base's, as in backoff: no fetch here).
            let tip = git::branch_tip(branch).ok();
            let tree = tip.and_then(|c| store.load_tree_local(c.tree).ok());
            let dirs = store.dir_table(tree.unwrap_or(base_tree));
            let mut writer = IndexWriter::new(self.stat, 1 << 20);
            // Workspace inodes come from the path (and with shared inodes the
            // content), so the index can be written up front.
            store.write_index(&dirs, &mut writer, |path, _, e| {
                let shared = (self.share_inodes && !e.is_dir())
                    .then(|| shared::ino_of(&store.file(e.id)?, b"", path))
                    .flatten();
                shared.unwrap_or_else(|| inode::path_local(path)) as u32
            });
            crate::fsutil::write_atomic(index, &writer.finish())
        })
        .map_err(|e| fail("registering worktree", e))?;
        if moved && let Err(e) = untracked::drop_moved(&admin) {
            warn!("workspace {branch}: keeping the untracked cache of its old path: {e:#}");
        }
        info!(
            "workspace {branch}: {} at {}",
            if created { "created" } else { "resumed" },
            base
        );
        let ws = Arc::new(ws);
        let slot = self.add(branch, Registered::Workspace(ws.clone()));
        watch(Arc::downgrade(&ws), store.clone(), branch.to_string());
        if walk {
            self.prewarm(branch);
        }
        Ok(inode::ws(slot, 0))
    }
}

/// How long removing a workspace waits for requests in flight in it.
const IN_FLIGHT_WAIT: Duration = Duration::from_secs(5);

/// How often workspaces check whether their branch moved (see `workspace::rebase`).
const SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// What `Workspaces::resolve` without `open` returns where it would open
/// something: the lookup goes to an open thread (`fs::opens`).
pub const WOULD_OPEN: Errno = Errno::EAGAIN;

/// Keeps the workspace's base at its branch tip while the workspace exists.
fn watch(ws: Weak<Workspace>, store: Arc<Store>, branch: String) {
    let name = format!("sync {branch}");
    let spawned = thread::Builder::new().name(name).spawn({
        let branch = branch.clone();
        move || {
            let mut last_error = String::new();
            let mut swept = false;
            loop {
                thread::sleep(SYNC_INTERVAL);
                let Some(ws) = ws.upgrade() else { return };
                if ws.removing.load(Ordering::Acquire) {
                    continue;
                }
                let synced = ws.sync(&store);
                let at_tip = synced.is_ok();
                match synced {
                    Ok(()) => last_error.clear(),
                    Err(e) if promisor::is_quiet(&e) => {
                        log::debug!("workspace {branch}: moving the base to the branch tip: {e:#}");
                    }
                    Err(e) => {
                        let e = format!("{e:#}");
                        if e != last_error {
                            error!("workspace {branch}: moving the base to the branch tip: {e}");
                            last_error = e;
                        }
                    }
                }
                // Once a mount, after a sync that went through (the base is
                // the one upper's directories are compared with), and only
                // here: no request waits on it.
                if at_tip && !swept {
                    swept = ws.prune_empty_dirs(&store);
                }
            }
        }
    });
    if let Err(e) = spawned {
        error!("workspace {branch}: can't start its sync thread: {e}");
    }
}

/// Waits until requests in flight in taken-out workspace `ws` (of `branch`)
/// finished (the sync thread's too; the registry holds one reference, the
/// caller another), then asks `refuse_if_used`.
fn settle(
    branch: &str,
    ws: &Arc<Workspace>,
    refuse_if_used: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    while Arc::strong_count(ws) > 2 && started.elapsed() < IN_FLIGHT_WAIT {
        thread::sleep(Duration::from_millis(10));
    }
    if Arc::strong_count(ws) > 2 {
        return Err(Refusal::InUse.error(format!("workspace {branch} is busy; try again")));
    }
    refuse_if_used()
}
