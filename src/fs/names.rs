//! Telling the kernel when the names in the mount root or a namespace directory
//! changed (a snapshot or workspace was opened or removed), so those
//! directories can have long attribute TTLs like everything else. With a zero
//! TTL instead, every absolute path through the mount cost a `getattr` of the
//! root (the kernel re-checks permissions on each directory a path passes,
//! `default_permissions`).
//!
//! The kernel is told from the lookup that added the name, before it replies,
//! so the caller's next listing already shows the name. `inval_inode` doesn't
//! wait on requests in flight (unlike `inval_entry`, it takes no directory
//! lock). A listing that was in flight meanwhile can still be cached after it;
//! the directories' new mtime drops it when their attributes are next read.

use std::os::unix::ffi::OsStrExt;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};

use fuser::{INodeNo, Notifier};
use log::{debug, error};
use parking_lot::Mutex;

/// Threads invalidating entries for `entry_later`: an invalidation waits for
/// its directory's lock, which a request parked in a stalled workspace can
/// hold for long; more threads let the others' go on meanwhile.
const LATER_THREADS: usize = 4;

#[derive(Default)]
pub struct NameChanges {
    notifier: OnceLock<Notifier>,
    /// Entries to invalidate from threads of their own (`entry_later`).
    later: OnceLock<Sender<(u64, Vec<u8>)>>,
}

impl NameChanges {
    /// The session's notifier: it exists once mounted, before any request.
    /// Starts the threads `entry_later` sends to.
    pub fn set_notifier(&self, notifier: Notifier) {
        let (tx, rx) = mpsc::channel::<(u64, Vec<u8>)>();
        let rx = Arc::new(Mutex::new(rx));
        let mut started = 0;
        for i in 0..LATER_THREADS {
            let (rx, worker) = (rx.clone(), notifier.clone());
            let spawned = std::thread::Builder::new()
                .name(format!("inval-entry-{i}"))
                .spawn(move || {
                    loop {
                        // The lock held only to take one.
                        let next = rx.lock().recv();
                        let Ok((parent, name)) = next else { break };
                        inval_entry(&worker, parent, &name);
                    }
                });
            match spawned {
                Ok(_) => started += 1,
                Err(e) => error!("starting an entry invalidation thread: {e}"),
            }
        }
        if started > 0 {
            let _ = self.later.set(tx);
        }
        let _ = self.notifier.set(notifier);
    }

    /// As `entry`, but from other threads: may be called while serving a
    /// request in `parent`.
    pub fn entry_later(&self, parent: u64, name: &[u8]) {
        let sent = self.later.get().map(|tx| tx.send((parent, name.to_vec())));
        if !matches!(sent, Some(Ok(()))) {
            let name = String::from_utf8_lossy(name);
            error!("no thread to invalidate {name:?} in inode {parent}");
        }
    }

    /// Name `name` in directory `parent` (the root or a namespace) was removed.
    /// Not to be called while serving a request in `parent`: invalidating an
    /// entry takes the directory's lock, which the request holds.
    pub fn removed(&self, parent: u64, name: &[u8]) {
        self.entry(parent, name);
        self.changed(&[parent]);
    }

    /// What name `name` in directory `parent` is changed (a view's path):
    /// the kernel drops its entry. As for `removed`, not while serving a
    /// request in `parent`.
    pub fn entry(&self, parent: u64, name: &[u8]) {
        if let Some(notifier) = self.notifier.get() {
            inval_entry(notifier, parent, name);
        }
    }

    /// The names in directories `inodes` changed (or, for a view's files,
    /// their attributes and content).
    pub fn changed(&self, inodes: &[u64]) {
        let Some(notifier) = self.notifier.get() else {
            return;
        };
        for &ino in inodes {
            // Offset 0, length 0: the attributes and the whole cached listing.
            // Fails harmlessly if the kernel holds no such inode.
            if let Err(e) = notifier.inval_inode(INodeNo(ino), 0, 0) {
                debug!("invalidating inode {ino}: {e}");
            }
        }
    }
}

/// Has the kernel drop entry `name` in directory `parent`.
fn inval_entry(notifier: &Notifier, parent: u64, name: &[u8]) {
    let name = std::ffi::OsStr::from_bytes(name);
    if let Err(e) = notifier.inval_entry(INodeNo(parent), name) {
        debug!("invalidating {name:?} in inode {parent}: {e}");
    }
}
