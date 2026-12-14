//! Shared workspace file inodes (the default; off with `gitfold mount
//! --no-share-inodes`).
//!
//! A workspace file unchanged from its base (lower, not stamped by a rebase,
//! never demoted) is served with the inode of its content and path
//! (`inode::shared`), the same in every workspace, so N workspaces of one
//! commit hold one page-cache copy instead of N. The path is part of it so
//! that identical files at two paths stay two files (`mv a b` and `cp a b`
//! refuse or do nothing on one file). The first modifying request on such an
//! inode is answered `ESTALE`: an open for writing or truncation, a setattr,
//! or an unlink or rename of its name (the kernel would drop the inode's link
//! count, in every workspace). The request's task is recorded here (`stale`);
//! the kernel then walks the path again with `LOOKUP_REVAL`, in the same
//! task, and that task's lookup of the name (`lookup`) gives the path its
//! private, path-derived inode for the rest of the mount
//! (`Workspace::demoted`), where the request proceeds as without sharing.
//! Needs kernel opens (writes would reach the inode without one) with
//! `FOPEN_KEEP_CACHE` (else every open drops the shared page cache).
//!
//! Only non-executable regular files are shared: a symlink has no page cache
//! worth sharing, and an executable one run in one workspace would make an
//! open for writing in another fail with `ETXTBSY` before the request reaches
//! the daemon (the kernel denies writes to an inode being executed).
//!
//! Shared inodes have no nodes: the kernel's references to them aren't
//! counted, and a request on one needs no workspace (its content is the blob).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gix::objs::tree::EntryKind;
use parking_lot::{Mutex, RwLock};

use crate::inode;
use crate::store::{FileRec, Store};

/// How long a demotion waits for its task's retried lookup: long, as that
/// lookup may park behind a held workspace (a base move); a pending entry not
/// consumed (an fd-based request, not retried) can at worst demote a path that
/// task looks up meanwhile, which costs only sharing.
const PENDING: Duration = Duration::from_secs(60);

/// Whether a lookup gives a file its shared inode.
pub enum Share {
    Shared(u64),
    /// The task retrying a modifying request on its shared inode: private from
    /// now on.
    Demote,
    Private,
}

/// What a workspace lookup asks for a file that may be shared, with its file
/// id and directory path (`Workspace::lookup`).
pub type ShareFn<'a> = &'a dyn Fn(u32, &[u8]) -> Share;

/// The shared inode stored file `rec` would have at `dir/name`: non-executable
/// regular files only (see above).
pub fn ino_of(rec: &FileRec, dir: &[u8], name: &[u8]) -> Option<u64> {
    (rec.kind == EntryKind::Blob).then(|| inode::shared(rec.oid.as_bytes(), dir, name))
}

#[derive(Default)]
pub struct Shared {
    /// File id of each shared inode handed out; a second file whose inode
    /// collides stays private. Never pruned (the kernel's references to
    /// shared inodes aren't counted): an entry per file and path workspaces
    /// looked up, some tens of bytes each.
    files: RwLock<HashMap<u64, u32>>,
    /// (task id, shared inode answered ESTALE) -> when. Keyed by both, as a
    /// rename has two, and tasks outside the daemon's pid namespace all come
    /// as pid 0.
    pending: Mutex<HashMap<(u32, u64), Instant>>,
    /// Whether `pending` may hold anything: lookups skip its lock otherwise.
    any_pending: AtomicBool,
}

impl Shared {
    /// The shared inode of file `file_id` at `dir/name`, recording it; none
    /// for files not shared and colliding ones.
    pub fn ino(&self, store: &Store, file_id: u32, dir: &[u8], name: &[u8]) -> Option<u64> {
        let ino = ino_of(&store.file(file_id)?, dir, name)?;
        if let Some(&id) = self.files.read().get(&ino) {
            return (id == file_id).then_some(ino);
        }
        let mut files = self.files.write();
        let id = *files.entry(ino).or_insert(file_id);
        (id == file_id).then_some(ino)
    }

    /// The file a shared inode stands for.
    pub fn file(&self, ino: u64) -> Option<u32> {
        self.files.read().get(&ino).copied()
    }

    /// Task `pid` was answered ESTALE on shared inode `ino`.
    pub fn stale(&self, pid: u32, ino: u64) {
        let mut pending = self.pending.lock();
        let now = Instant::now();
        pending.retain(|_, at| now - *at < PENDING);
        pending.insert((pid, ino), now);
        self.any_pending.store(true, Ordering::Release);
    }

    /// For task `pid`'s lookup of file `file_id` at `dir/name`: its shared
    /// inode, unless the task is retrying a request answered ESTALE on it
    /// (then demoted).
    pub fn lookup(&self, store: &Store, pid: u32, file_id: u32, dir: &[u8], name: &[u8]) -> Share {
        let Some(ino) = self.ino(store, file_id, dir, name) else {
            return Share::Private;
        };
        if !self.any_pending.load(Ordering::Acquire) {
            return Share::Shared(ino);
        }
        // Few entries: each is taken by the retry right after it, but for
        // fd-based requests (not retried), which expire.
        let mut pending = self.pending.lock();
        let now = Instant::now();
        let demote = pending
            .remove(&(pid, ino))
            .is_some_and(|at| now - at < PENDING);
        pending.retain(|_, at| now - *at < PENDING);
        if pending.is_empty() {
            self.any_pending.store(false, Ordering::Release);
        }
        if demote {
            Share::Demote
        } else {
            Share::Shared(ino)
        }
    }
}
