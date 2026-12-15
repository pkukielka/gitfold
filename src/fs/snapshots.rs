//! The `@<rev>` directories (at the root or in `@` namespaces): resolving
//! names, creating snapshots (shared trees, worktree registration, git index)
//! and listing them.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use fuser::Errno;
use gix::ObjectId;
use log::{error, info, warn};
use parking_lot::{Mutex, RwLock};

use crate::git::index::{IndexWriter, StatInfo};
use crate::git::promisor;
use crate::git::worktree;
use crate::git::{self, Commit};
use crate::inode;
use crate::prewarm::{self, Prewarm};
use crate::store::{DirRec, Store};

/// One root entry. Every name gets its own slot, and so its own directory
/// inodes, since a directory can't have two parents in the kernel, and its own
/// worktree registration. Names that resolve to the same commit share `dirs`.
pub struct Snapshot {
    commit: ObjectId,
    /// Content of the virtual `.git` file in the snapshot root.
    pub gitfile: Arc<Vec<u8>>,
    dirs: Arc<[DirRec]>,
    /// The registration's admin directory.
    admin: PathBuf,
}

struct Root {
    /// Snapshot directory name -> slot.
    names: Vec<(Vec<u8>, u32)>,
    /// Bumped whenever a snapshot is added, invalidating the cached root listing.
    mtime: SystemTime,
}

pub struct Snapshots {
    common_dir: PathBuf,
    mount_point: PathBuf,
    stat: StatInfo,
    prewarm: Prewarm,
    prewarm_threads: usize,
    /// Indexed by slot; `None` once removed (slots, so inodes, aren't reused).
    list: RwLock<Vec<Option<Arc<Snapshot>>>>,
    root: Mutex<Root>,
    /// Serializes snapshot creation.
    creating: Mutex<()>,
    /// Size of the last index written; preallocates the next one (~38 MB on chromium).
    last_index_len: AtomicUsize,
}

impl Snapshots {
    pub fn new(
        common_dir: PathBuf,
        mount_point: PathBuf,
        stat: StatInfo,
        prewarm: Prewarm,
        prewarm_threads: usize,
    ) -> Self {
        Snapshots {
            common_dir,
            mount_point,
            stat,
            prewarm,
            prewarm_threads,
            list: RwLock::new(Vec::new()),
            root: Mutex::new(Root {
                names: Vec::new(),
                mtime: SystemTime::now(),
            }),
            creating: Mutex::new(()),
            last_index_len: AtomicUsize::new(0),
        }
    }

    pub fn get(&self, slot: u32) -> Result<Arc<Snapshot>, Errno> {
        self.list
            .read()
            .get(slot as usize)
            .cloned()
            .flatten()
            .ok_or(Errno::ENOENT)
    }

    pub fn dir_rec(&self, slot: u32, dir: u32) -> Result<DirRec, Errno> {
        // Under the list's guard, not through `get`: no shared refcount to bump
        // for every entry a walk looks up.
        let list = self.list.read();
        let snapshot = list.get(slot as usize).and_then(Option::as_ref);
        let rec = snapshot.and_then(|s| s.dirs.get(dir as usize).copied());
        rec.ok_or(Errno::ENOENT)
    }

    /// The commit of open snapshot `name`.
    pub fn commit_of(&self, name: &[u8]) -> Option<ObjectId> {
        let ino = self.existing(name)?;
        let Some(inode::Ino::Dir { slot, .. }) = inode::decode(ino) else {
            return None;
        };
        self.get(slot).ok().map(|s| s.commit)
    }

    /// Walks open snapshot `name` (see `prewarm`) again.
    pub fn prewarm(&self, name: &[u8]) {
        let ino = self.existing(name);
        let Some(inode::Ino::Dir { slot, .. }) = ino.and_then(inode::decode) else {
            return;
        };
        if let Ok(snapshot) = self.get(slot) {
            let path = self.mount_point.join(OsStr::from_bytes(name));
            let walk = Some(snapshot.admin.clone());
            prewarm::spawn(path, walk, self.prewarm, self.prewarm_threads);
        }
    }

    /// How many names were added to the root; only grows.
    pub fn name_count(&self) -> usize {
        self.list.read().len()
    }

    /// Removes snapshot `name` (`@<rev>`), then calls
    /// `remove_registration(open)`, with the commit it shows if it is open.
    /// An open one leaves the root first, then
    /// `refuse_if_used()` may refuse; its inodes stay valid until all
    /// succeeded, and it is put back if not. No snapshot is opened meanwhile.
    /// Returns `remove_registration`'s result and whether it was open.
    pub fn remove<T>(
        &self,
        name: &[u8],
        refuse_if_used: impl FnOnce() -> anyhow::Result<()>,
        remove_registration: impl FnOnce(Option<&ObjectId>) -> anyhow::Result<T>,
    ) -> anyhow::Result<(T, bool)> {
        let _creating = self.creating.lock();
        let slot = {
            let mut root = self.root.lock();
            let at = root.names.iter().position(|(n, _)| n == name);
            at.map(|at| {
                root.mtime = SystemTime::now();
                root.names.remove(at).1
            })
        };
        let result = (|| {
            let commit = match slot {
                Some(slot) => {
                    let snapshot = self
                        .get(slot)
                        .map_err(|_| anyhow::anyhow!("snapshot gone"))?;
                    refuse_if_used()?;
                    Some(snapshot.commit)
                }
                None => None,
            };
            remove_registration(commit.as_ref())
        })();
        if let Some(slot) = slot {
            match result {
                Ok(_) => self.list.write()[slot as usize] = None,
                Err(_) => {
                    let mut root = self.root.lock();
                    root.names.push((name.to_vec(), slot));
                    root.mtime = SystemTime::now();
                }
            }
        }
        result.map(|t| (t, slot.is_some()))
    }

    pub fn root_mtime(&self) -> SystemTime {
        self.root.lock().mtime
    }

    /// (inode, last component) of the snapshots directly below `prefix` ("" for
    /// the mount root, `@origin` for `@origin/main`), copied so callers can stat
    /// entries (which locks the root again) while iterating.
    pub fn children(&self, prefix: &str) -> Vec<(u64, Vec<u8>)> {
        (self.root.lock().names.iter())
            .filter_map(|(name, slot)| {
                let rest = super::child_name(prefix, name)?;
                Some((inode::dir(*slot, 0), rest.to_vec()))
            })
            .collect()
    }

    /// The root inode of an already opened snapshot.
    pub fn existing(&self, name: &[u8]) -> Option<u64> {
        let root = self.root.lock();
        let (_, slot) = root.names.iter().find(|(n, _)| n == name)?;
        Some(inode::dir(*slot, 0))
    }

    /// Resolves `@<rev>` to a snapshot root inode, creating the snapshot on
    /// first use; `writing` is held while it is (`Workspaces::writing`).
    pub fn resolve<G>(
        &self,
        store: &Store,
        name: &[u8],
        writing: impl FnOnce() -> Result<G, Errno>,
    ) -> Result<u64, Errno> {
        if let Some(ino) = self.existing(name) {
            return Ok(ino);
        }
        // Other names stay silent: shells and file managers probe for files like
        // `.git` or `.hidden` in every directory, including the root.
        let spec = name.strip_prefix(b"@").ok_or(Errno::ENOENT)?;
        let spec = std::str::from_utf8(spec).map_err(|_| {
            warn!(
                "cannot resolve {}: not UTF-8",
                String::from_utf8_lossy(name)
            );
            Errno::ENOENT
        })?;
        let commit = git::resolve(spec).map_err(|e| {
            warn!("cannot resolve @{spec}: {e:#}");
            Errno::ENOENT
        })?;
        // Before the creation lock: a partial clone fetches what is missing.
        let (started, before) = (Instant::now(), store.stats());
        let loaded = Loaded {
            root: store
                .load_tree(commit.tree)
                .map_err(|e| load_failed(&format!("reading tree for {spec}"), e))?,
            started,
            before,
            took: started.elapsed(),
        };

        let _writing = writing()?;
        let _creating = self.creating.lock();
        if let Some(ino) = self.existing(name) {
            return Ok(ino);
        }
        let path = self.mount_point.join(OsStr::from_bytes(name));
        // Another name may already resolve to the same commit: new slot (own
        // directory inodes) and registration, same directory table.
        let existing = (self.list.read().iter().flatten())
            .find(|s| s.commit == commit.id)
            .map(|s| s.dirs.clone());
        let snapshot = match existing {
            Some(dirs) => {
                let (snapshot, index) = self.register(store, spec, commit.id, dirs, &path)?;
                info!(
                    "snapshot {spec} -> {}: trees of an open name; index {:?} ({} MB), write {:?}",
                    commit.id,
                    index.took,
                    index.bytes >> 20,
                    index.write
                );
                snapshot
            }
            None => self.create(store, spec, commit, loaded, &path)?,
        };
        let walk = snapshot.admin.clone();
        let slot = {
            let mut list = self.list.write();
            list.push(Some(Arc::new(snapshot)));
            (list.len() - 1) as u32
        };
        {
            let mut root = self.root.lock();
            root.names.push((name.to_vec(), slot));
            root.mtime = SystemTime::now();
        }
        prewarm::spawn(path, Some(walk), self.prewarm, self.prewarm_threads);
        Ok(inode::dir(slot, 0))
    }

    fn create(
        &self,
        store: &Store,
        spec: &str,
        commit: Commit,
        loaded: Loaded,
        path: &Path,
    ) -> Result<Snapshot, Errno> {
        let Loaded {
            root,
            started,
            before,
            took: t_trees,
        } = loaded;
        let dirs = store.dir_table(root);
        let n_dirs = dirs.len();
        let (snapshot, index) = self.register(store, spec, commit.id, dirs.into(), path)?;
        let after = store.stats();
        info!(
            "snapshot {spec} -> {}: {} files, {n_dirs} dirs; new: {} trees, {} entries, {} files; \
             trees {t_trees:?}, index {:?} ({} MB), write {:?}, total {:?}",
            commit.id,
            index.count,
            after.trees - before.trees,
            after.entries - before.entries,
            after.files - before.files,
            index.took,
            index.bytes >> 20,
            index.write,
            started.elapsed()
        );
        // Hand memory freed after a large tree load back to the OS instead of keeping
        // it for the life of the mount.
        unsafe { libc::malloc_trim(0) };
        Ok(snapshot)
    }

    /// Registers snapshot `@<spec>` at `path`, of `commit` with directory
    /// table `dirs`: its worktree, with the git index written anew.
    fn register(
        &self,
        store: &Store,
        spec: &str,
        commit: ObjectId,
        dirs: Arc<[DirRec]>,
        path: &Path,
    ) -> Result<(Snapshot, Written), Errno> {
        let started = Instant::now();
        let capacity = self.last_index_len.load(Ordering::Relaxed);
        let mut writer = IndexWriter::new(self.stat, capacity + capacity / 8);
        // The index keeps only the low 32 bits of the inode, which don't depend on the slot.
        store.write_index(&dirs, &mut writer, |_, rec, e| rec.child_ino(0, e) as u32);
        let count = writer.len();
        let index = writer.finish();
        self.last_index_len.store(index.len(), Ordering::Relaxed);
        let took = started.elapsed();
        let admin = worktree::register(&self.common_dir, spec, &commit, &index, &path.join(".git"))
            .map_err(|e| load_failed(&format!("registering worktree for {spec}"), e))?;
        let written = Written {
            count,
            bytes: index.len(),
            took,
            write: started.elapsed() - took,
        };
        let gitfile = format!("gitdir: {}\n", admin.display()).into_bytes();
        let snapshot = Snapshot {
            commit,
            gitfile: Arc::new(gitfile),
            dirs,
            admin,
        };
        Ok((snapshot, written))
    }
}

/// What `Snapshots::register` wrote: the index's entries and size, how long
/// building it took, and writing the registration.
struct Written {
    count: u32,
    bytes: usize,
    took: Duration,
    write: Duration,
}

/// A commit's tree, loaded before the creation lock, and what that took.
struct Loaded {
    root: u32,
    started: Instant,
    before: crate::store::Stats,
    took: std::time::Duration,
}

/// Logs failure `e` of `what` (at debug level if `promisor::is_quiet`: a
/// fetch's backoff refusal, its failure logged once) and turns it into EIO.
pub(super) fn load_failed(what: &str, e: anyhow::Error) -> Errno {
    match promisor::is_quiet(&e) {
        true => log::debug!("{what}: {e:#}"),
        false => error!("{what}: {e:#}"),
    }
    Errno::EIO
}
