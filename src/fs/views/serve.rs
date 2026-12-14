//! The views served under the mount (`@committed/<branch>/`), by slot: each
//! a `Shown` swapped whole when it is refreshed (`watch`), and the nodes the
//! kernel holds in it (path-derived ids, as in workspaces, so a path keeps its
//! inode across refreshes).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fuser::Errno;
use log::{error, info};
use parking_lot::lock_api::ArcRwLockReadGuard;
use parking_lot::{Condvar, Mutex, RawRwLock, RwLock};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::lives::Lives;
use super::merge::Private;
use super::shown::{Changed, Obj, Shown};
use super::watch::{self, Trees, Watch};
use crate::fs::NameChanges;
use crate::fs::offsets;
use crate::fs::park::{self, Parked, would_block};
use crate::fs::snapshots::load_failed;
use crate::fs::workspace::nodes::Nodes;
use crate::fs::workspaces::Workspaces;
use crate::inode;
use crate::state::{join, name, parent};
use crate::store::Store;

/// Which views: of committed tips, or of workspaces as they are.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Committed,
    Live,
}

impl Kind {
    /// Its name below `@` (`@committed`, `@live`).
    pub fn name(self) -> &'static str {
        match self {
            Kind::Committed => "committed",
            Kind::Live => "live",
        }
    }

    /// Its name's first letter.
    fn initial(self) -> char {
        self.name().chars().next().unwrap_or('?')
    }
}

/// How long a view goes unaccessed before it rests (no refreshes): a minute,
/// or `GITFOLD_VIEW_REST_SECS`.
pub fn rests_after() -> Duration {
    static AFTER: OnceLock<Duration> = OnceLock::new();
    *AFTER.get_or_init(|| {
        let secs = std::env::var("GITFOLD_VIEW_REST_SECS").ok();
        Duration::from_secs(secs.and_then(|s| s.parse().ok()).unwrap_or(60))
    })
}
/// How many threads at most run a view's parked requests, and apart its
/// parked reads: unlike a workspace's, they needn't run in order (nothing
/// changes; the kernel orders those that depend on each other), and each may
/// load a tree or a blob.
const PARKED_THREADS: usize = 4;

/// How long the requests to a resting view wait for it to be fresh (parked).
const WAKE_WAIT: Duration = Duration::from_secs(5);

/// A view's rest: when it was last accessed, whether it rests, and the
/// requests waiting for it to wake (`ViewDir::serving`, `watch`).
pub struct Rest {
    /// The last access, in milliseconds since `EPOCH`.
    accessed: AtomicU64,
    resting: AtomicBool,
    /// Until when the requests to it wait for it to wake, once it was
    /// accessed resting: `WAKE_WAIT` after the first access, for all.
    lock: Mutex<Option<Instant>>,
    woken: Condvar,
}

/// What the watch of a view does next (`Rest::tick`).
pub enum Tick {
    /// Refreshes it, its live trees made again once quiet.
    Refresh,
    /// Refreshes it at once: it was accessed resting.
    Wake,
    /// Not accessed for long: it is to rest (`Rest::rest`).
    Idle,
    /// Nothing: it rests on.
    Rests,
}

/// Milliseconds since the first call.
fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl Rest {
    fn new(resting: bool) -> Rest {
        Rest {
            accessed: AtomicU64::new(now_ms()),
            resting: AtomicBool::new(resting),
            lock: Mutex::new(None),
            woken: Condvar::new(),
        }
    }

    /// Accessed: if it rests, its watch is woken, and this waits for it to
    /// be refreshed, until `WAKE_WAIT` after the wake was asked for (then
    /// it shows what it last did). Inline, the request parks instead
    /// (`fs::park`): a wake runs git on the workspaces, through request
    /// threads.
    fn reached(&self) -> Result<(), Errno> {
        let Some(until) = self.access(true) else {
            return Ok(());
        };
        if Instant::now() >= until {
            return Ok(());
        }
        if park::fresh() {
            return Err(would_block());
        }
        let mut lock = self.lock.lock();
        while self.resting.load(Ordering::Acquire) {
            if self.woken.wait_until(&mut lock, until).timed_out() {
                break;
            }
        }
        Ok(())
    }

    /// Accessed, by a request that doesn't wait for a wake: if it rests,
    /// its watch is woken.
    fn accessed(&self) {
        self.access(false);
    }

    /// Accessed: if it rests, its watch is woken; with `waits`, until when
    /// requests wait for it to wake (`WAKE_WAIT` after the first that does:
    /// one that doesn't wait doesn't shorten the others' wait).
    fn access(&self, waits: bool) -> Option<Instant> {
        self.accessed.store(now_ms(), Ordering::Relaxed);
        if !self.resting.load(Ordering::Acquire) {
            return None;
        }
        let mut lock = self.lock.lock();
        // Again under the lock, which `woke` takes: a deadline set past it
        // would hold for the next wake.
        if !self.resting.load(Ordering::Acquire) {
            return None;
        }
        self.woken.notify_all();
        waits.then(|| *lock.get_or_insert_with(|| Instant::now() + WAKE_WAIT))
    }

    /// For the watch: waits `interval` (unless it was woken), then says what
    /// to do.
    pub fn tick(&self, interval: Duration) -> Tick {
        let mut lock = self.lock.lock();
        let idle = || {
            let since = now_ms().saturating_sub(self.accessed.load(Ordering::Relaxed));
            Duration::from_millis(since) >= rests_after()
        };
        if !(self.resting.load(Ordering::Acquire) && !idle()) {
            self.woken.wait_for(&mut lock, interval);
        }
        match (self.resting.load(Ordering::Acquire), idle()) {
            (true, true) => Tick::Rests,
            (true, false) => Tick::Wake,
            (false, true) => Tick::Idle,
            (false, false) => Tick::Refresh,
        }
    }

    /// For the watch: it rests from now on.
    pub fn rest(&self) {
        let mut lock = self.lock.lock();
        *lock = None; // its next wake waits anew
        self.resting.store(true, Ordering::Release);
    }

    /// For the watch: refreshed after a wake; the requests waiting go on.
    pub fn woke(&self) {
        let mut lock = self.lock.lock();
        *lock = None; // the next wake waits anew
        self.resting.store(false, Ordering::Release);
        self.woken.notify_all();
    }
}

/// What a view inode is, with its time.
pub enum Item {
    Dir(SystemTime),
    /// A file or symlink: its store file id.
    File(u32, SystemTime),
    Summary(Arc<Vec<u8>>, SystemTime),
}

impl Item {
    /// `obj` at `path` of `shown`.
    fn of(shown: &Shown, obj: &Obj, path: &[u8]) -> Item {
        match obj {
            Obj::Dir => Item::Dir(shown.time(path)),
            Obj::File(id) => Item::File(*id, shown.time(path)),
            Obj::Summary(data) => Item::Summary(data.clone(), shown.time(path)),
        }
    }
}

/// A directory's entries with their readdir offsets, in offset order (see
/// `offsets`), kept while the kernel pages through them.
pub struct Listing {
    /// What they were listed from.
    shown: Arc<Shown>,
    pub dir: Vec<u8>,
    pub entries: Vec<offsets::Entry<Obj>>,
}

/// One served view.
pub struct ViewDir {
    pub slot: u32,
    /// Below the mount root, e.g. `@committed/api`.
    pub name: String,
    /// The directory its root is listed in (`@committed`, or a namespace
    /// below it).
    pub parent: u64,
    /// Its rest (`watch`).
    pub rest: Rest,
    shown: RwLock<Arc<Shown>>,
    nodes: Mutex<Nodes>,
    listings: Mutex<HashMap<u64, Arc<Listing>>>,
    /// Taken shared by requests while they are served, exclusively by
    /// `swap` to wait for them.
    gate: Arc<RwLock<()>>,
    /// Its requests parked, waiting for it to wake or for a swap, run on
    /// threads of its own (`fs::park`).
    pub parked: Parked,
    /// Its reads (and readlinks) parked, waiting for a swap: apart, not
    /// behind requests waiting for a wake (the wake tells the kernel to drop
    /// pages, which may wait for those: the kernel locks a page it reads).
    pub reads: Parked,
}

/// A view held for a request (`ViewDir::serving`).
pub type Serving = ArcRwLockReadGuard<RawRwLock, ()>;

impl ViewDir {
    pub fn shown(&self) -> Arc<Shown> {
        self.shown.read().clone()
    }

    /// Replaces what it shows with `shown`, where `changed` paths differ:
    /// first waits for the requests in flight (and holds new ones off), so no
    /// reply from the old view reaches the kernel after it is told what
    /// changed, and no lookup claims a node from the old view. A path whose
    /// kind changed (a file now a directory) gets a node of its own: the
    /// kernel's inode keeps its type.
    pub fn swap(&self, shown: Shown, changed: &[Changed]) {
        let _gate = self.gate.write();
        let mut nodes = self.nodes.lock();
        for c in changed.iter().filter(|c| c.retyped) {
            if let Some(dir) = held(&nodes, parent(&c.path)) {
                nodes.orphan(dir, name(&c.path));
            }
        }
        *self.shown.write() = Arc::new(shown);
        self.listings.lock().clear();
    }

    /// Held while a request in it is served and replied to (`swap`), once
    /// it is awake (`Rest::reached`). Inline, a request that would wait for
    /// either parks instead (`fs::park`).
    pub fn serving(&self) -> Result<Serving, Errno> {
        self.rest.reached()?;
        self.gate()
    }

    /// Held while a read (or a readlink) in it is served: as `serving`, but
    /// it doesn't wait for a resting view to wake, and may answer from what
    /// the view last showed. It holds a page of the file (a symlink's too),
    /// which the wake tells the kernel to drop; waiting, it would hold the
    /// wake up. The lookups and attributes before it waited. Owned: a read's reply runs where its file's load ends,
    /// which can be a loading thread that read's own load waited for.
    pub fn reading(&self) -> Result<Serving, Errno> {
        self.rest.accessed();
        self.gate()
    }

    /// The gate, shared: inline, not past a swap of over `PARK_AFTER`.
    fn gate(&self) -> Result<Serving, Errno> {
        park::lock_or_park(|t| self.gate.try_read_arc_for(t), || self.gate.read_arc())
    }

    /// The path of node `local` (`""`: the root).
    fn path(&self, local: u64) -> Result<Vec<u8>, Errno> {
        self.nodes.lock().path(local).ok_or(Errno::ENOENT)
    }

    /// The node the kernel holds for `path`, if it holds one.
    pub fn held(&self, path: &[u8]) -> Option<u64> {
        held(&self.nodes.lock(), path)
    }

    /// What node `local` is.
    pub fn get(&self, store: &Store, local: u64) -> Result<Item, Errno> {
        let shown = self.shown();
        let path = self.path(local)?;
        let obj = shown.obj(store, &path).ok_or(Errno::ENOENT)?;
        Ok(Item::of(&shown, &obj, &path))
    }

    /// Looks up `name` in directory `parent`, counting the kernel's
    /// reference: its local id and what it is.
    pub fn lookup(&self, store: &Store, parent: u64, name: &[u8]) -> Result<(u64, Item), Errno> {
        let shown = self.shown();
        let dir = self.path(parent)?;
        let path = join(&dir, name);
        let obj = shown.obj(store, &path).ok_or(Errno::ENOENT)?;
        let local = self.nodes.lock().claim(parent, name, &dir);
        Ok((local, Item::of(&shown, &obj, &path)))
    }

    /// The listing of directory `local`, built once per refresh while the
    /// kernel pages through it.
    pub fn listing(&self, store: &Store, local: u64) -> Result<Arc<Listing>, Errno> {
        let shown = self.shown();
        if let Some(l) = self.listings.lock().get(&local)
            && Arc::ptr_eq(&l.shown, &shown)
        {
            return Ok(l.clone());
        }
        let dir = self.path(local)?;
        let entries = match shown.list(store, &dir) {
            Some(entries) => offsets::order(entries),
            None if shown.obj(store, &dir).is_none() => return Err(Errno::ENOENT),
            None => return Err(Errno::ENOTDIR),
        };
        let listing = Arc::new(Listing {
            shown,
            dir,
            entries,
        });
        self.listings.lock().insert(local, listing.clone());
        Ok(listing)
    }

    /// The kernel read the listing of `local` to its end.
    pub fn listed(&self, local: u64) {
        self.listings.lock().remove(&local);
    }

    /// What entry `name` of `listing` is, with its local id: claimed (one
    /// more kernel reference) for readdirplus, else only peeked.
    pub fn entry(
        &self,
        listing: &Listing,
        parent: u64,
        name: &[u8],
        obj: &Obj,
        claim: bool,
    ) -> (u64, Item) {
        let mut nodes = self.nodes.lock();
        let local = match claim {
            true => nodes.claim(parent, name, &listing.dir),
            false => nodes.peek(parent, name, &listing.dir),
        };
        let item = Item::of(&listing.shown, obj, &join(&listing.dir, name));
        (local, item)
    }

    pub fn forget(&self, local: u64, n: u64) {
        self.nodes.lock().forget(local, n);
    }
}

/// The node held for `path` in `nodes`, if any.
fn held(nodes: &Nodes, path: &[u8]) -> Option<u64> {
    if path.is_empty() {
        return Some(0);
    }
    let mut local = 0;
    for name in path.split(|b| *b == b'/') {
        local = nodes.existing(local, name)?;
    }
    Some(local)
}

/// The served views, by slot (never reused: a slot's inodes stay its own).
pub struct Views {
    pub(super) common_dir: PathBuf,
    pub(super) store: Arc<Store>,
    names: Arc<NameChanges>,
    workspaces: Arc<Workspaces>,
    /// The live trees of workspaces, shared by the `@live` views and the
    /// conflict notices.
    pub(super) lives: Arc<Lives>,
    list: RwLock<Vec<Arc<ViewDir>>>,
    creating: Mutex<()>,
    /// Bumped when a view opens: the namespace listings holding it changed.
    mtime: Mutex<SystemTime>,
    /// Where the views' merges are made, once the first view opens (or
    /// the conflict notices first need it).
    private: Mutex<Option<Arc<Private>>>,
}

impl Views {
    pub fn new(
        common_dir: PathBuf,
        store: Arc<Store>,
        names: Arc<NameChanges>,
        workspaces: Arc<Workspaces>,
    ) -> Views {
        let lives = Lives::new(store.clone(), names.clone(), workspaces.clone());
        Views {
            common_dir,
            store,
            names,
            workspaces,
            lives: Arc::new(lives),
            list: RwLock::default(),
            creating: Mutex::default(),
            mtime: Mutex::new(SystemTime::now()),
            private: Mutex::default(),
        }
    }

    pub fn get(&self, slot: u32) -> Result<Arc<ViewDir>, Errno> {
        self.list
            .read()
            .get(slot as usize)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    /// When a view last opened.
    pub fn mtime(&self) -> SystemTime {
        *self.mtime.lock()
    }

    /// The private repository the views are merged in, made when the first
    /// view opens (`merge::Private::create`). EIO if it can't be.
    pub(super) fn private(&self) -> Result<Arc<Private>, Errno> {
        let mut private = self.private.lock();
        if let Some(p) = &*private {
            return Ok(p.clone());
        }
        let made = Private::create(&self.common_dir).map_err(|e| {
            error!("views: making their private repository: {e:#}");
            Errno::EIO
        })?;
        Ok(private.insert(Arc::new(made)).clone())
    }

    /// The workspace of `branch` was removed: its live tree goes (`Lives::forget`).
    pub fn workspace_removed(&self, branch: &str) {
        let Some(private) = self.private.lock().clone() else {
            return;
        };
        self.lives.forget(&private, branch);
    }

    /// How many views were opened; only grows.
    pub fn len(&self) -> usize {
        self.list.read().len()
    }

    /// The open view `name`.
    fn find(&self, name: &str) -> Option<Arc<ViewDir>> {
        self.list.read().iter().find(|v| v.name == name).cloned()
    }

    /// The root inode of the open view `name`, accessed: a resting one is
    /// woken, not waited for (the requests in it are, `ViewDir::serving`).
    pub fn existing(&self, name: &str) -> Option<u64> {
        let view = self.find(name)?;
        view.rest.accessed();
        Some(inode::view(view.slot, 0))
    }

    /// (inode, last component) of the views directly below `prefix`.
    pub fn children(&self, prefix: &str) -> Vec<(u64, Vec<u8>)> {
        (self.list.read().iter())
            .filter_map(|v| {
                let rest = crate::fs::child_name(prefix, v.name.as_bytes())?;
                Some((inode::view(v.slot, 0), rest.to_vec()))
            })
            .collect()
    }

    /// Opens view `name` (`@committed/<branch>`, `@live/<branch>`: `kind`)
    /// of local branch `branch`, listed in directory `parent`: built now,
    /// then kept current (`watch`). EIO if it can't be built.
    pub fn open(&self, name: &str, branch: &str, kind: Kind, parent: u64) -> Result<u64, Errno> {
        if let Some(view) = self.find(name) {
            return Ok(inode::view(view.slot, 0));
        }
        let ctx = watch::Context {
            common_dir: self.common_dir.clone(),
            store: self.store.clone(),
            names: self.names.clone(),
            branch: branch.to_string(),
            private: self.private()?,
            key: format!("{}/{}", kind.name(), crate::state::workspace_id(branch)),
            name: name.to_string(),
            kind,
            workspaces: self.workspaces.clone(),
            lives: self.lives.clone(),
        };
        // Built without `creating`: a build can fetch (minutes), and the
        // watches build side by side anyway. Lookups open a name one at a
        // time (`fs::opens`); a build of a view opened meanwhile is dropped.
        let mut watch = Watch::default();
        let built = watch.next(&ctx, None, Trees::Tips).and_then(|built| {
            built.ok_or_else(|| anyhow::anyhow!("nothing built")) // the first always is
        });
        let (shown, _, commit) = built.map_err(|e| load_failed(&format!("view {name}"), e))?;
        let _writing = self.workspaces.writing(&format!("view {name}"))?;
        let creating = self.creating.lock();
        if let Some(view) = self.find(name) {
            return Ok(inode::view(view.slot, 0));
        }
        if let Err(e) = ctx.private.shown(&ctx.key, commit) {
            error!("view {name}: {e:#}");
        }
        let mut list = self.list.write();
        let slot = list.len() as u32;
        let view = Arc::new(ViewDir {
            slot,
            name: name.to_string(),
            parent,
            // An `@live` view opens with the tips: its first requests wait for
            // the workspaces (`ViewDir::serving`).
            rest: Rest::new(kind == Kind::Live),
            shown: RwLock::new(Arc::new(shown)),
            nodes: Mutex::default(),
            listings: Mutex::default(),
            gate: Arc::default(),
            // Threads named short (15 bytes show): `pc api` for
            // `@committed/api`'s requests, `rc api` for its reads.
            parked: Parked::with_threads(
                format!("view {name}"),
                format!("p{} {branch}", kind.initial()),
                PARKED_THREADS,
            ),
            reads: Parked::with_threads(
                format!("view {name} reads"),
                format!("r{} {branch}", kind.initial()),
                PARKED_THREADS,
            ),
        });
        list.push(view.clone());
        *self.mtime.lock() = SystemTime::now();
        drop(list);
        info!("view {name} opened");
        watch::spawn(Arc::downgrade(&view), ctx, watch);
        drop(creating);
        // Walked once, as a snapshot is: not when it wakes (what changed
        // meanwhile the kernel was told to forget); an `@live` view once it
        // shows the workspaces (`watch::spawn`).
        if kind == Kind::Committed {
            self.workspaces.walk(name);
        }
        Ok(inode::view(slot, 0))
    }
}
