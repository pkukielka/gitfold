//! FUSE view of a git repository: read-only snapshots of any revision
//! (`<mount>/@<rev>/<path>`), writable branch workspaces
//! (`<mount>/<branch>/<path>`), and read-only views of a branch merged with
//! those built on it (`<mount>/@committed/<branch>/<path>`).
//!
//! Snapshot contents are immutable, so entries, attributes and page cache are
//! cached by the kernel indefinitely; after the first walk, `find`/`grep`/
//! `git status` are served mostly without calling into this process.
//! Workspaces change only through this file system, or without visible effect
//! (`workspace::rebase`), so the kernel's caches stay coherent with them too.
//! Views change without the kernel seeing it; they tell it what changed
//! (`views::watch`).
//!
//! Nothing is stored per snapshot node: inode numbers encode where to find an
//! entry (see `inode`), trees and files live in the shared `Store`, and a
//! snapshot only owns one `DirRec` per directory.
//!
//! - `mod.rs`: the FUSE adapter, translating requests into the calls below.
//! - `view`: what an inode is (attributes, lookups, listings, content).
//! - `snapshots`: the `@<rev>` directories and their creation.
//! - `workspaces`: branch workspaces and namespace directories by name.
//! - `workspace`: one workspace: lower/upper merged view and its mutations.
//! - `content`: content kept between the reads of one file.
//! - `opens`: lookups that open a snapshot, workspace or view, off the
//!   request threads.
//! - `names`: telling the kernel when names in the root or a namespace changed.
//! - `offsets`: readdir offsets that stay valid while a directory changes.
//! - `removal`: removing a workspace or snapshot while mounted.
//! - `stats`: operation counters.
//! - `views`: the read-only views of a branch and those built on it.

mod content;
mod names;
mod offsets;
mod opens;
mod park;
mod removal;
mod shared;
mod snapshots;
mod stats;
mod view;
mod views;
pub mod workspace;
mod workspaces;

pub use views::Kind as ViewKind;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, BsdFileFlags, Errno, FileAttr, FileHandle, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use log::{error, info};

use crate::git::index::StatInfo;
use crate::inode;
use crate::prewarm::Prewarm;
use crate::store::Store;
use content::ContentCache;
pub use names::NameChanges;
use opens::Opens;
use park::Parked;
pub use removal::Removal;
use snapshots::Snapshots;
use stats::{Counters, IoTimer, bump};
use view::Content;
use views::{Serving, ViewDir, Views};
use workspace::{Held, Obj, Workspace};
use workspaces::WOULD_OPEN;
pub use workspaces::Workspaces;

/// For tests (`GITFOLD_TEST_HANG`): a name in the mount root whose lookup is
/// never answered, as a request thread stuck behind a lock would leave it;
/// with `GITFOLD_TEST_HANG_SELF` the daemon looks it up itself too
/// (`daemon::serve`).
pub fn test_hang() -> Option<&'static OsStr> {
    static HANG: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    HANG.get_or_init(|| std::env::var_os("GITFOLD_TEST_HANG"))
        .as_deref()
}

/// Snapshots never change, workspaces change only through this file system
/// (which the kernel sees), and views tell the kernel what changed
/// (`views::watch`): let the kernel cache them "forever". The root and
/// namespace directories gain names on first lookup; the kernel is told then
/// (see `names`).
const IMMUTABLE_TTL: Duration = Duration::from_secs(365 * 24 * 3600);
/// Not cached: negative entries for names in the root and namespace directories
/// that can appear later (a branch created after a failed lookup).
const NO_CACHE: Duration = Duration::ZERO;
/// Files this large or larger, outside views (`read_now`), load on
/// `Core::loads`; smaller ones on the request thread, since waking a loading
/// thread for each costs more than it saves. Measured on a first `rg` over
/// Chromium (most files smaller, 8 KB on average) with 4 request threads,
/// 16 KiB was fastest: every file on the loading threads took 30% longer (and
/// 6% longer than none there), 64 KiB 4% longer, 4 KiB 11%.
const INLINE_BYTES: u64 = 16 << 10;

/// Fsyncs running at once (`Core::syncs`); more queue.
const SYNC_THREADS: usize = 4;

pub struct Options {
    /// Let the kernel skip open/release round trips (`FUSE_NO_OPEN_SUPPORT`).
    pub no_open: bool,
    pub prewarm: Prewarm,
    pub prewarm_threads: usize,
    /// Record the files read in workspaces, unless a branch says otherwise
    /// (`workspace::reads`).
    pub track_reads: bool,
    /// Give workspace files unchanged from their base the inode of their
    /// content and path (`shared`); turns opens on whatever `no_open` says.
    pub share_inodes: bool,
}

/// The file system the kernel talks to: its state lives in `Core`, shared,
/// so a request can be answered from another thread (`admit`).
pub struct GitFold {
    core: Arc<Core>,
}

impl std::ops::Deref for GitFold {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl GitFold {
    pub fn new(
        common_dir: PathBuf,
        mount_point: PathBuf,
        opts: Options,
        names: Arc<NameChanges>,
    ) -> GitFold {
        let core = Core::new(common_dir, mount_point, opts, names);
        GitFold {
            core: Arc::new(core),
        }
    }
}

pub struct Core {
    no_open: bool,
    /// See `shared`.
    share_inodes: bool,
    shared: shared::Shared,
    stat: StatInfo,
    store: Arc<Store>,
    snapshots: Arc<Snapshots>,
    workspaces: Arc<Workspaces>,
    views: Arc<Views>,
    content: ContentCache,
    /// Decompresses files of `INLINE_BYTES` or more for reads, a thread per
    /// CPU; none if it couldn't start (they load in place).
    loads: Option<rayon::ThreadPool>,
    counters: Arc<Counters>,
    names: Arc<NameChanges>,
    /// See `Removal::closed`.
    removals_closed: Arc<parking_lot::Mutex<bool>>,
    /// Lookups that may open something, off the request threads.
    opens: Opens,
    /// Fsyncs, off the request threads: they wait for the disk. Not on a
    /// workspace's parked-request thread, which would hold the requests
    /// after them (rg's reads too) until the sync ends: only one that
    /// parked, as the workspace was held, syncs there.
    syncs: Opens,
    /// Set as unmounting starts: lookups on open threads then open nothing
    /// (`lookup_opening`). Not `removals_closed`, held by a removal while it
    /// runs.
    unmounting: AtomicBool,
}

impl Core {
    fn new(
        common_dir: PathBuf,
        mount_point: PathBuf,
        opts: Options,
        names: Arc<NameChanges>,
    ) -> Core {
        let stat = StatInfo {
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
        };
        let store: Arc<Store> = Arc::default();
        let workspaces = Arc::new(Workspaces::new(
            common_dir.clone(),
            mount_point.clone(),
            stat,
            opts.prewarm,
            opts.prewarm_threads,
            opts.track_reads,
            opts.share_inodes,
        ));
        let views = Arc::new(Views::new(
            common_dir.clone(),
            store.clone(),
            names.clone(),
            workspaces.clone(),
        ));
        // Commit steps seen in workspaces, checked for conflicts to tell.
        workspaces.set_commits(views::notices(Arc::downgrade(&views)));
        Core {
            no_open: opts.no_open && !opts.share_inodes,
            share_inodes: opts.share_inodes,
            shared: shared::Shared::default(),
            stat,
            store,
            views,
            snapshots: Arc::new(Snapshots::new(
                common_dir.clone(),
                mount_point.clone(),
                stat,
                opts.prewarm,
                opts.prewarm_threads,
            )),
            workspaces,
            content: ContentCache::new(),
            loads: rayon::ThreadPoolBuilder::new()
                // Not rayon's default, which follows `RAYON_NUM_THREADS`.
                .num_threads(std::thread::available_parallelism().map_or(8, |n| n.get()))
                .thread_name(|i| format!("load-{i}"))
                // Panics are caught in the jobs (`content`); this is a backstop.
                .panic_handler(|_| ())
                .build()
                .inspect_err(|e| error!("starting the loading threads: {e}; files load in place"))
                .ok(),
            names,
            removals_closed: Arc::default(),
            opens: Opens::new(opens::THREADS, "open"),
            syncs: Opens::new(SYNC_THREADS, "sync"),
            unmounting: AtomicBool::new(false),
            counters: Arc::default(),
        }
    }

    /// The workspaces, for the control requests on them (`prewarm`,
    /// `track-reads`, a fork).
    pub fn workspaces(&self) -> Arc<Workspaces> {
        self.workspaces.clone()
    }

    /// The object store, its trees shared by the mount's views (and by
    /// `gitfold list`'s counts).
    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    /// What removes workspaces and snapshots while mounted.
    pub fn removal(&self) -> Removal {
        Removal {
            common_dir: self.workspaces.common_dir().to_path_buf(),
            mount_point: self.workspaces.mount_point().to_path_buf(),
            store: self.store.clone(),
            snapshots: self.snapshots.clone(),
            workspaces: self.workspaces.clone(),
            names: self.names.clone(),
            views: self.views.clone(),
            closed: self.removals_closed.clone(),
        }
    }

    /// Creates an entry in workspace directory `parent` with `make(ws, local)`;
    /// returns its attributes.
    fn new_entry(
        &self,
        parent: INodeNo,
        make: impl FnOnce(&Workspace, u64) -> Result<(u64, Obj), Errno>,
    ) -> Result<FileAttr, Errno> {
        let (slot, ws, local) = self.writable(parent)?;
        // `make` counts the kernel's reference to the new node (see `workspace::nodes`).
        let (child, obj) = make(&ws, local)?;
        self.obj_attr(inode::ws(slot, child), &obj)
    }

    /// The view inode `ino` is in, if it is a view's: requests in it hold
    /// its gate while served and replied to (`ViewDir::swap`).
    fn view_of(&self, ino: u64) -> Option<Arc<ViewDir>> {
        match inode::decode(ino)? {
            inode::Ino::View { slot, .. } => self.views.get(slot).ok(),
            _ => None,
        }
    }

    /// The view inode `ino` is in, if any, held for a request
    /// (`ViewDir::serving`); an error: the request parks.
    fn serving(&self, ino: u64) -> Result<Option<Serving>, Errno> {
        self.view_of(ino).map(|v| v.serving()).transpose()
    }

    /// As `serving`, for a read (`ViewDir::reading`).
    fn reading(&self, ino: u64) -> Result<Option<Serving>, Errno> {
        self.view_of(ino).map(|v| v.reading()).transpose()
    }

    /// Answers a modifying request of task `pid` on shared inode `ino`:
    /// ESTALE, so the kernel retries it on the private inode its lookup gets
    /// (`shared`).
    fn stale(&self, pid: u32, ino: u64) -> Errno {
        bump(&self.counters.stale);
        self.shared.stale(pid, ino);
        Errno::ESTALE
    }

    /// For an unlink or rename by task `pid` of `name` in workspace directory
    /// `local`: whether the kernel holds a shared inode for the name, which it
    /// would change in every workspace (its link count, its ctime), so the
    /// request gets ESTALE (`stale`). One the file no longer has needs no
    /// demotion: the retried lookup gives the private inode anyway.
    fn stale_name(&self, pid: u32, ws: &Workspace, local: u64, name: &[u8]) -> Result<bool, Errno> {
        if !self.share_inodes {
            return Ok(false);
        }
        let ino = |file_id, dir: &[u8]| self.shared.ino(&self.store, file_id, dir, name);
        Ok(match ws.held(&self.store, local, name, ino)? {
            Held::Node => false,
            Held::Shared(ino) => {
                self.stale(pid, ino);
                true
            }
            Held::WasShared => {
                bump(&self.counters.stale);
                true
            }
        })
    }

    /// The workspace and local id of a workspace entry inode (see `ws_node_ino`).
    fn ws_entry(&self, ino: u64) -> Option<(Arc<Workspace>, u64)> {
        let (slot, local) = ws_node_ino(ino)?;
        match self.workspaces.get(slot).ok()? {
            workspaces::Slot::Workspace(ws) => Some((ws, local)),
            workspaces::Slot::Namespace(_) => None,
        }
    }
}

/// (slot, local id) of a workspace entry inode with a node: not a workspace or
/// namespace directory itself, nor `.git` or the task link.
fn ws_node_ino(ino: u64) -> Option<(u32, u64)> {
    match inode::decode(ino)? {
        inode::Ino::Ws { slot, local } if local != 0 && !workspace::is_virtual_local(local) => {
            Some((slot, local))
        }
        _ => None,
    }
}

/// Answers `reply` with `answer`, unless the request running inline stopped
/// to park (`park::parks`): then `reply` goes back, unanswered, to park
/// with the request (`GitFold::admit`).
fn unless_parked<R>(reply: R, answer: impl FnOnce(R)) -> Option<R> {
    if park::parks() {
        return Some(reply);
    }
    answer(reply);
    None
}

/// Replies with `attr` (kept long), or the error.
fn reply_attr(result: Result<FileAttr, Errno>, reply: ReplyAttr) {
    match result {
        Ok(attr) => reply.attr(&IMMUTABLE_TTL, &attr),
        Err(e) => reply.error(e),
    }
}

/// The last component of `path` if it is directly below `prefix` ("" for the
/// mount root).
fn child_name<'a>(prefix: &str, path: &'a [u8]) -> Option<&'a [u8]> {
    let rest = if prefix.is_empty() {
        path
    } else {
        path.strip_prefix(prefix.as_bytes())?.strip_prefix(b"/")?
    };
    (!rest.contains(&b'/')).then_some(rest)
}

fn reply_entry(result: Result<FileAttr, Errno>, reply: ReplyEntry) {
    match result {
        Ok(attr) => reply.entry(&IMMUTABLE_TTL, &attr, Generation(0)),
        Err(e) => reply.error(e),
    }
}

fn time(t: TimeOrNow) -> SystemTime {
    match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    }
}

fn reply_empty(result: Result<(), Errno>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

impl Filesystem for GitFold {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let mut flags = vec![
            InitFlags::FUSE_DO_READDIRPLUS,
            InitFlags::FUSE_PARALLEL_DIROPS,
            InitFlags::FUSE_CACHE_SYMLINKS,
            InitFlags::FUSE_NO_OPENDIR_SUPPORT,
        ];
        if self.no_open {
            flags.push(InitFlags::FUSE_NO_OPEN_SUPPORT);
        }
        for flag in flags {
            if config.add_capabilities(flag).is_err() {
                info!("kernel does not support {flag:?}");
            }
        }
        let _ = config.set_max_readahead(1 << 20);
        Ok(())
    }

    fn destroy(&mut self) {
        // Waits for a removal, and the long requests (copying a workspace), in
        // progress.
        self.unmounting.store(true, Ordering::SeqCst);
        *self.removals_closed.lock() = true;
        self.workspaces.close_requests();
        self.workspaces.sync_all(&self.store);
        self.counters.log(self.store.stats());
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (name, pid) = (name.to_owned(), req.pid());
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.lookup_or_open(parent, &name, pid, reply)
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.core
            .admit(ino.0, reply, move |fs, reply| fs.getattr_now(ino, reply));
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        // Only set with `FUSE_HANDLE_KILLPRIV_V2`, which `init` doesn't ask for.
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if let Some(inode::Ino::Shared) = inode::decode(ino.0) {
            bump(&self.counters.setattr);
            let owner =
                uid.is_none_or(|u| u == self.stat.uid) && gid.is_none_or(|g| g == self.stat.gid);
            if owner && mode.is_none() && size.is_none() && atime.is_none() && mtime.is_none() {
                // Changes nothing (`chown` to the owner): no demotion.
                return reply_attr(self.attr(ino.0), reply);
            }
            return reply.error(self.stale(req.pid(), ino.0));
        }
        self.core.admit(ino.0, reply, move |fs, reply| {
            fs.setattr_now(ino, mode, uid, gid, size, atime, mtime, reply)
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        // As a read: the kernel caches symlinks in pages (`CACHE_SYMLINKS`).
        self.core
            .admit_read(ino.0, reply, move |fs, reply| fs.readlink_now(ino, reply));
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        // Read-only outside workspaces; special files aren't supported inside.
        reply.error(self.writable(parent).err().unwrap_or(Errno::EPERM));
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        // Files belong to the mount's owner, whoever creates them.
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.mkdir_now(parent, &name, mode, umask, reply)
        });
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (name, pid) = (name.to_owned(), req.pid());
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.unlink_now(parent, &name, pid, reply)
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.rmdir_now(parent, &name, reply)
        });
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let link_name = link_name.to_owned();
        let target = target.to_path_buf();
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.symlink_now(parent, &link_name, &target, reply)
        });
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        // Only with `RENAME_WHITEOUT`, which `rename_now` refuses.
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let (name, newname, pid) = (name.to_owned(), newname.to_owned(), req.pid());
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.rename_now(parent, &name, newparent, &newname, flags, pid, reply)
        });
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        // Read-only outside workspaces; hard links aren't supported inside.
        reply.error(self.writable(newparent).err().unwrap_or(Errno::EPERM));
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if let Some(inode::Ino::Shared) = inode::decode(ino.0)
            && (flags.0 & libc::O_ACCMODE != libc::O_RDONLY || flags.0 & libc::O_TRUNC != 0)
        {
            return reply.error(self.stale(req.pid(), ino.0));
        }
        self.core.admit(ino.0, reply, move |fs, reply| {
            fs.open_now(ino, flags, reply)
        });
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let name = name.to_owned();
        self.core.admit(parent.0, reply, move |fs, reply| {
            fs.create_now(parent, &name, mode, umask, reply)
        });
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.core.admit_read(ino.0, reply, move |fs, reply| {
            fs.read_now(ino, offset, size, reply)
        });
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        // As `admit`, but the data is copied only to park the write.
        let Some(parked) = self.parked_of(ino.0, false) else {
            self.write_now(ino, offset, data, reply); // parks only in a workspace or a view
            return;
        };
        let Some(reply) = park::inline(|| self.write_now(ino, offset, data, reply)) else {
            return;
        };
        let (core, data) = (Arc::clone(&self.core), data.to_vec());
        parked.park(Box::new(move || {
            core.write_now(ino, offset, &data, reply); // waits there
        }));
    }

    // ENOSYS makes the kernel stop sending these for the rest of the mount.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        // Keyed by inode, which changes little: the kernel sends one fsync of
        // a file at a time (it holds the inode's lock). One whose workspace
        // is held parks there, as any request: waiting here, a few would
        // hold up every other workspace's fsyncs.
        let core = Arc::clone(&self.core);
        let sync = move || core.admit(ino.0, reply, move |fs, reply| fs.fsync_now(ino, reply));
        self.syncs.run(ino.0.to_string(), Box::new(sync));
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        if let Some((slot, local)) = ws_node_ino(ino.0)
            && let Some(ws) = self.workspaces.get_for_forget(slot)
        {
            ws.forget(local, nlookup);
        }
        if let Some(inode::Ino::View { slot, local }) = inode::decode(ino.0)
            && let Ok(view) = self.views.get(slot)
        {
            view.forget(local, nlookup);
        }
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        bump(&self.counters.opendir);
        // The kernel stops sending opendir/releasedir after the first ENOSYS and still
        // caches listings, invalidating them itself when it changes a directory.
        reply.error(Errno::ENOSYS);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        self.core.admit(ino.0, reply, move |fs, reply| {
            fs.readdir_now(ino, offset, reply)
        });
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectoryPlus,
    ) {
        self.core.admit(ino.0, reply, move |fs, reply| {
            fs.readdirplus_now(ino, offset, reply)
        });
    }

    fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        let st = match inode::decode(ino.0) {
            // In no one workspace, but on the file system all their upper
            // files are (the repository's).
            Some(inode::Ino::Shared) => workspace::statvfs(self.workspaces.common_dir()),
            _ => self.writable(ino).and_then(|(_, ws, _)| ws.statfs()),
        };
        match st {
            Ok(st) => reply.statfs(
                st.f_blocks,
                st.f_bfree,
                st.f_bavail,
                st.f_files,
                st.f_ffree,
                st.f_bsize as u32,
                st.f_namemax as u32,
                st.f_frsize as u32,
            ),
            Err(_) => reply.statfs(0, 0, 0, 0, 0, 512, 255, 0),
        }
    }
}

/// The requests that may wait in a workspace (its lock, a copy) or a view
/// (its wake, a swap), which park there instead (`Core::admit`, `fs::park`):
/// answered here, on a request thread or the workspace's or view's
/// parked-request thread. Every handler that may wait so goes through
/// `admit`; the others (mknod, link, flush, statfs, forget ...) don't.
impl Core {
    // fuser's `setattr`, less what it doesn't use.
    #[allow(clippy::too_many_arguments)]
    fn setattr_now(
        &self,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        reply: ReplyAttr,
    ) -> Option<ReplyAttr> {
        bump(&self.counters.setattr);
        let result = self.writable(ino).and_then(|(_, ws, local)| {
            if uid.is_some_and(|u| u != self.stat.uid) || gid.is_some_and(|g| g != self.stat.gid) {
                return Err(Errno::EPERM);
            }
            let obj = ws.setattr(
                &self.store,
                local,
                mode,
                size,
                atime.map(time),
                mtime.map(time),
            )?;
            self.obj_attr(ino.0, &obj)
        });
        unless_parked(reply, |reply| reply_attr(result, reply))
    }

    fn mkdir_now(
        &self,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) -> Option<ReplyEntry> {
        bump(&self.counters.create);
        let result = self.new_entry(parent, |ws, local| {
            ws.mkdir(&self.store, local, name.as_bytes(), mode & !umask)
        });
        unless_parked(reply, |reply| reply_entry(result, reply))
    }

    fn unlink_now(
        &self,
        parent: INodeNo,
        name: &OsStr,
        pid: u32,
        reply: ReplyEmpty,
    ) -> Option<ReplyEmpty> {
        bump(&self.counters.remove);
        let result = self.writable(parent).and_then(|(_, ws, local)| {
            if self.stale_name(pid, &ws, local, name.as_bytes())? {
                return Err(Errno::ESTALE);
            }
            ws.unlink(&self.store, local, name.as_bytes())
        });
        unless_parked(reply, |reply| reply_empty(result, reply))
    }

    fn rmdir_now(&self, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) -> Option<ReplyEmpty> {
        bump(&self.counters.remove);
        let result = self
            .writable(parent)
            .and_then(|(_, ws, local)| ws.rmdir(&self.store, local, name.as_bytes()));
        unless_parked(reply, |reply| reply_empty(result, reply))
    }

    fn symlink_now(
        &self,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) -> Option<ReplyEntry> {
        bump(&self.counters.create);
        let result = self.new_entry(parent, |ws, local| {
            ws.symlink(&self.store, local, link_name.as_bytes(), target)
        });
        unless_parked(reply, |reply| reply_entry(result, reply))
    }

    #[allow(clippy::too_many_arguments)]
    fn rename_now(
        &self,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        pid: u32,
        reply: ReplyEmpty,
    ) -> Option<ReplyEmpty> {
        bump(&self.counters.rename);
        let result = (|| {
            // Only `RENAME_NOREPLACE` is supported: not exchanges, nor
            // whiteouts (which a plain rename would claim to have made).
            if flags.bits() & !RenameFlags::RENAME_NOREPLACE.bits() != 0 {
                return Err(Errno::EINVAL);
            }
            let (slot, ws, local) = self.writable(parent)?;
            let (new_slot, _, new_local) = self.writable(newparent)?;
            if new_slot != slot {
                return Err(Errno::EXDEV);
            }
            let noreplace = flags.contains(RenameFlags::RENAME_NOREPLACE);
            // Both names at once: the kernel retries only once. A target kept
            // (`noreplace`) isn't changed.
            let (old, new) = (name.as_bytes(), newname.as_bytes());
            let stale = self.stale_name(pid, &ws, local, old)?;
            if (!noreplace && self.stale_name(pid, &ws, new_local, new)?) || stale {
                return Err(Errno::ESTALE);
            }
            ws.rename(
                &self.store,
                local,
                name.as_bytes(),
                new_local,
                newname.as_bytes(),
                noreplace,
            )
        })();
        unless_parked(reply, |reply| reply_empty(result, reply))
    }

    fn open_now(&self, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) -> Option<ReplyOpen> {
        bump(&self.counters.open);
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY
            && let Err(e) = self.writable(ino)
        {
            reply.error(e);
            return None;
        }
        if self.no_open {
            // The kernel stops sending opens (and releases) after the first ENOSYS.
            reply.error(Errno::ENOSYS);
            return None;
        }
        let file = self.is_file(ino);
        unless_parked(reply, |reply| match file {
            // Content is loaded lazily on the first read; with FOPEN_KEEP_CACHE later
            // opens of the same file are served from the kernel page cache.
            Ok(true) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Ok(false) => reply.error(Errno::EISDIR),
            Err(e) => reply.error(e),
        })
    }

    fn create_now(
        &self,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyCreate,
    ) -> Option<ReplyCreate> {
        bump(&self.counters.create);
        let result = self.new_entry(parent, |ws, local| {
            ws.create(&self.store, local, name.as_bytes(), mode & !umask)
        });
        unless_parked(reply, |reply| match result {
            // No file handles: reads and writes are addressed by inode.
            Ok(attr) => reply.created(
                &IMMUTABLE_TTL,
                &attr,
                Generation(0),
                FileHandle(0),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e),
        })
    }

    /// A blob not cached of `INLINE_BYTES` or more, outside views, loads on a
    /// loading thread and replies from there; a read of one being loaded by
    /// another replies where that load ends (`ContentCache::read`), holding
    /// its view until then. The request thread serves other requests
    /// meanwhile.
    fn read_now(
        &self,
        ino: INodeNo,
        offset: u64,
        size: u32,
        reply: ReplyData,
    ) -> Option<ReplyData> {
        bump(&self.counters.read);
        let Ok(serving) = self.reading(ino.0) else {
            return Some(reply); // parks
        };
        let timer = IoTimer::start(&self.counters);
        let content = self.content(ino, offset, size);
        if park::parks() {
            return Some(reply);
        }
        let whole = move |data: &[u8], reply: ReplyData| {
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(size as usize).min(data.len());
            reply.data(&data[start..end]);
        };
        match content {
            Ok(Content::Whole(data)) => whole(&data, reply),
            Ok(Content::Range(data)) => reply.data(&data),
            Ok(Content::Blob(key, file_id)) => {
                // A view's reads load here, even a file whose load another
                // read queued on the pool: a swap waits for the loads of reads
                // holding the view, and mustn't for the pool's backlog.
                let in_view = serving.is_some();
                let replied = move |loaded: &content::Loaded| {
                    match loaded {
                        Ok(data) => whole(data, reply),
                        Err(e) => reply.error(*e),
                    }
                    drop((serving, timer));
                };
                // Only for a file not cached: cached reads don't take the
                // store's lock, held by tree loads.
                let plan = || {
                    let file = self.file(file_id)?;
                    let pool = self.loads.as_ref();
                    let pool = pool.filter(|_| file.size >= INLINE_BYTES && !in_view);
                    Ok((move || view::load_blob(file.oid), pool))
                };
                self.content.read(key, replied, plan, in_view);
            }
            Err(e) => reply.error(e),
        }
        None
    }

    fn write_now(
        &self,
        ino: INodeNo,
        offset: u64,
        data: &[u8],
        reply: ReplyWrite,
    ) -> Option<ReplyWrite> {
        bump(&self.counters.write);
        let result = self
            .writable(ino)
            .and_then(|(_, ws, local)| ws.write(&self.store, local, offset, data));
        unless_parked(reply, |reply| match result {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(e),
        })
    }

    /// On a sync thread (`syncs`), or parked on its workspace.
    fn fsync_now(&self, ino: INodeNo, reply: ReplyEmpty) -> Option<ReplyEmpty> {
        let result = match self.ws_entry(ino.0) {
            Some((ws, local)) => ws.fsync(&self.store, local),
            // Being removed: not synced.
            None if matches!(inode::decode(ino.0), Some(inode::Ino::Ws { .. })) => {
                self.attr(ino.0).map(|_| ())
            }
            None => Ok(()), // snapshot content is in git already
        };
        unless_parked(reply, |reply| reply_empty(result, reply))
    }

    /// Answers the lookup here, unless it would open something (`WOULD_OPEN`):
    /// then on an open thread (`fs::opens`), which may fetch. Its reply back
    /// if it stopped to park (`park::parks`).
    fn lookup_or_open(
        self: &Arc<Self>,
        parent: INodeNo,
        name: &OsStr,
        pid: u32,
        reply: ReplyEntry,
    ) -> Option<ReplyEntry> {
        bump(&self.counters.lookup);
        let reply = self.lookup_now(parent, name, pid, reply, false)?;
        if park::parks() {
            return Some(reply);
        }
        // One open per name: a namespace's inode stands for its path.
        let key = format!("{}/{}", parent.0, name.to_string_lossy());
        let (core, name) = (Arc::clone(self), name.to_owned());
        let open = move || core.lookup_opening(parent, &name, pid, reply);
        self.opens.run(key, Box::new(open));
        None
    }

    /// `lookup_now` on an open thread: nothing opens once unmounting started.
    /// One opening meanwhile writes nothing once its loads are done (and its
    /// fetches: unmounting doesn't wait for those; see `Workspaces::request`).
    fn lookup_opening(&self, parent: INodeNo, name: &OsStr, pid: u32, reply: ReplyEntry) {
        if self.unmounting.load(Ordering::SeqCst) {
            return reply.error(Errno::EIO);
        }
        self.lookup_now(parent, name, pid, reply, true);
    }

    /// Answers the lookup by task `pid`; without `open`, returns its reply
    /// where it would open something (`WOULD_OPEN`), or it stopped to park
    /// (`park::parks`); with `open`, always None.
    fn lookup_now(
        &self,
        parent: INodeNo,
        name: &OsStr,
        pid: u32,
        reply: ReplyEntry,
        open: bool,
    ) -> Option<ReplyEntry> {
        let Ok(_serving) = self.serving(parent.0) else {
            return Some(reply); // parks
        };
        let names_dir = self.is_names_dir(parent.0);
        let names_before = names_dir.then(|| self.name_count());
        if parent.0 == inode::ROOT && test_hang().is_some_and(|hang| name == hang) {
            // Never answered: the request thread stays here until the process
            // exits.
            loop {
                std::thread::park();
            }
        }
        let result = self.lookup_attr(parent, name.as_bytes(), open, pid);
        // Only `resolve` says so: in the root and namespace directories (an
        // EAGAIN elsewhere is an error).
        if (names_dir && !open && result == Err(WOULD_OPEN)) || park::parks() {
            return Some(reply);
        }
        // The lookup opened a snapshot or workspace, or a namespace on the
        // way to one: listings of names changed. Told
        // before replying, so the caller's next listing shows the name.
        if names_before.is_some_and(|before| self.name_count() != before) {
            self.names.changed(&self.names_dirs());
        }
        match result {
            // Names go away only through `gitfold remove` or a view's refresh, which
            // tell the kernel.
            Ok(attr) => reply.entry(&IMMUTABLE_TTL, &attr, Generation(0)),
            // A negative entry (inode 0): cached forever in snapshots, workspaces and
            // views (the kernel is told when their names change: by this mount, or a
            // view's refresh), and for dot names everywhere (never refs, nor revs),
            // not at all for other names in the root and namespace directories.
            // Without it, tools probing every directory for `.gitignore`, `.ignore`
            // or `.git` (rg) ask again on every run.
            Err(Errno::ENOENT) => {
                let cached = !names_dir || name.as_bytes().starts_with(b".");
                let ttl = if cached { &IMMUTABLE_TTL } else { &NO_CACHE };
                let negative = self.negative_attr();
                reply.entry_with_ttls(&NO_CACHE, ttl, &negative, Generation(0))
            }
            Err(e) => reply.error(e),
        }
        None
    }

    fn getattr_now(&self, ino: INodeNo, reply: ReplyAttr) -> Option<ReplyAttr> {
        bump(&self.counters.getattr);
        let Ok(_serving) = self.serving(ino.0) else {
            return Some(reply); // parks
        };
        let result = self.attr(ino.0);
        unless_parked(reply, |reply| reply_attr(result, reply))
    }

    fn readlink_now(&self, ino: INodeNo, reply: ReplyData) -> Option<ReplyData> {
        bump(&self.counters.readlink);
        let Ok(_serving) = self.reading(ino.0) else {
            return Some(reply); // parks
        };
        let result = self.link_target(ino);
        unless_parked(reply, |reply| match result {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        })
    }

    // A listing stops to park before adding anything: `Workspace::page`
    // takes the lock first.
    fn readdir_now(
        &self,
        ino: INodeNo,
        offset: u64,
        mut reply: ReplyDirectory,
    ) -> Option<ReplyDirectory> {
        bump(&self.counters.readdir);
        let Ok(_serving) = self.serving(ino.0) else {
            return Some(reply); // parks
        };
        let result = self.for_each_entry(ino, offset, false, |next, child, name, attr| {
            reply.add(INodeNo(child), next, attr.kind, OsStr::from_bytes(name))
        });
        unless_parked(reply, |reply| match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        })
    }

    fn readdirplus_now(
        &self,
        ino: INodeNo,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) -> Option<ReplyDirectoryPlus> {
        bump(&self.counters.readdir);
        let Ok(_serving) = self.serving(ino.0) else {
            return Some(reply); // parks
        };
        let result = self.for_each_entry(ino, offset, true, |next, child, name, attr| {
            reply.add(
                INodeNo(child),
                next,
                OsStr::from_bytes(name),
                &IMMUTABLE_TTL,
                &attr,
                Generation(0),
            )
        });
        unless_parked(reply, |reply| match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        })
    }
}

impl Core {
    /// Runs request `job` with its `reply` inline, or parks it on the
    /// workspace or view inode `ino` is in if it stops where it would wait
    /// (`job` gives its reply back; see `fs::park`). Parked, it runs again
    /// from the start on that one's thread.
    fn admit<R: Send + 'static>(
        self: &Arc<Self>,
        ino: u64,
        reply: R,
        job: impl Fn(&Arc<Core>, R) -> Option<R> + Send + 'static,
    ) {
        self.admit_on(self.parked_of(ino, false), reply, job);
    }

    /// As `admit`, for a read: in a view, parked apart (`ViewDir::reads`).
    fn admit_read<R: Send + 'static>(
        self: &Arc<Self>,
        ino: u64,
        reply: R,
        job: impl Fn(&Arc<Core>, R) -> Option<R> + Send + 'static,
    ) {
        self.admit_on(self.parked_of(ino, true), reply, job);
    }

    /// As `admit`, parking on `parked`. Taken before the request runs: one
    /// elsewhere (the root, a namespace) can't park, it waits where it is;
    /// and a workspace being removed is still where its requests park.
    fn admit_on<R: Send + 'static>(
        self: &Arc<Self>,
        parked: Option<Parked>,
        reply: R,
        job: impl Fn(&Arc<Core>, R) -> Option<R> + Send + 'static,
    ) {
        let Some(parked) = parked else {
            job(self, reply); // parks only in a workspace or a view
            return;
        };
        let Some(reply) = park::inline(|| job(self, reply)) else {
            return;
        };
        let core = Arc::clone(self);
        parked.park(Box::new(move || {
            job(&core, reply); // waits there: never gives its reply back
        }));
    }

    /// Where requests to inode `ino` park: the workspace or view it is in
    /// (a view's `reads` for a read).
    fn parked_of(&self, ino: u64, read: bool) -> Option<Parked> {
        match inode::decode(ino)? {
            inode::Ino::Ws { slot, .. } => match self.workspaces.get(slot).ok()? {
                workspaces::Slot::Workspace(ws) => Some(ws.parked.clone()),
                workspaces::Slot::Namespace(_) => None,
            },
            _ => {
                let view = self.view_of(ino)?;
                Some(if read { &view.reads } else { &view.parked }.clone())
            }
        }
    }
}
