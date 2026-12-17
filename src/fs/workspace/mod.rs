//! A writable workspace: a branch checked out as a linked worktree, shown as its
//! base commit's tree (the lower layer, from the shared store) overlaid with the
//! files changed in it (the upper layer: real files under
//! `.git/gitfold/<id>/upper`).
//!
//! Deleting a lower entry records a whiteout for its path; a directory created
//! over a whiteout is opaque (its lower children stay hidden). Whiteouts and
//! opaque markers are persisted next to `upper` (`markers`), so a workspace
//! survives unmount.
//!
//! Inodes are `inode::ws(slot, local)`, with `local` derived from the path at
//! first lookup (stable across remounts, so the workspace's git index stays
//! valid) and kept for the node's lifetime, so renames keep the inode the kernel
//! holds.
//!
//! The base follows the branch tip (`rebase`), without visible effect.
//!
//! - `nodes`: local id ↔ (parent, name) table.
//! - `rebase`: moving the base to the branch tip.
//! - `reads`: recording the files read in it (`gitfold overlaps`).
//! - `times`: timestamps of files dropped from upper, and of directories
//!   removed from it once empty (only the mount uses them).
//! - `write`: mutations and copy-up.
//!
//! What a workspace stores, and what commands read from it without a mount
//! (its changes, the removal rules, forks, the task folder), is `state`.

pub(in crate::fs) mod nodes;
mod reads;
mod rebase;
mod times;
mod waits;
mod write;

pub use write::statvfs;

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use anyhow::{Context, Result};
use fuser::Errno;
use gix::ObjectId;
use parking_lot::{Mutex, RwLock};

use crate::fs::offsets;
use crate::fs::park::Parked;
use crate::fs::shared::{Share, ShareFn};
use crate::fs::views::Step;
use crate::fsutil::not_found;
use crate::git;
use crate::inode;
use crate::state::markers::{Markers, hidden};
use crate::state::task::TaskDir;
use crate::state::{self, StateDir, join};
use crate::store::{Lower, Store};
use nodes::Nodes;
use times::{Stamp, Times};
use waits::Waits;

/// `local` of the virtual `.git` file in the workspace root.
pub const GITFILE_LOCAL: u64 = inode::WS_LOCAL_MASK;
/// `local` of the virtual symlink to the task folder in the workspace root.
pub const TASKLINK_LOCAL: u64 = inode::WS_LOCAL_MASK - 1;

/// Whether `local` is a virtual entry of the workspace root, without a node.
pub fn is_virtual_local(local: u64) -> bool {
    local == GITFILE_LOCAL || local == TASKLINK_LOCAL
}

/// The inode a lookup gives an entry: its node's local id, or a shared one.
pub enum Found {
    Node(u64),
    /// A node for a file demoted by this lookup (`fs::shared`).
    Demoted(u64),
    Shared(u64),
}

/// What the kernel holds for a name (`Workspace::held`).
pub enum Held {
    /// Its node, a virtual inode, or nothing.
    Node,
    /// Shared inode.
    Shared(u64),
    /// A shared inode the file no longer has (no longer unchanged).
    WasShared,
}

/// What a path is in the merged view.
pub enum Obj {
    Upper(Metadata),
    /// `stamp`: the times it showed as an upper directory, before it was
    /// removed from upper, empty (see `rebase`).
    LowerDir {
        stamp: Option<Stamp>,
    },
    /// `stamp`: the times it showed as before a rebase made it lower (see `rebase`).
    LowerFile {
        file_id: u32,
        stamp: Option<Stamp>,
    },
}

impl Obj {
    pub fn is_dir(&self) -> bool {
        match self {
            Obj::Upper(m) => m.is_dir(),
            Obj::LowerDir { .. } => true,
            Obj::LowerFile { .. } => false,
        }
    }
}

pub struct Workspace {
    /// `state.upper()`, kept: every path resolution starts from it.
    upper: PathBuf,
    /// The task folder, if it has one (see `with_task_folder`).
    task: Option<TaskDir>,
    /// Where its state and its worktree registration are, its repository and
    /// branch.
    state: StateDir,
    /// The commit its pin ref (`StateDir::pin_ref`) was last set to.
    pinned: Mutex<Option<ObjectId>>,
    /// The last rebase failed, maybe after copying files up, or none ran yet in
    /// this process (a killed one may have left unsynced copies; see `rebase`).
    rebase_failed: AtomicBool,
    /// Content of the virtual `.git` file in the workspace root.
    pub gitfile: Arc<Vec<u8>>,
    /// Everything the merged view is computed from but upper; also the lock
    /// every mutation takes exclusively and every read shared, taken through
    /// `shared` and `exclusive`, which time the waits.
    layers: RwLock<Layers>,
    /// The waits for `layers` (see `waited`).
    waits: Waits,
    /// Its requests parked, to run in order on a thread of its own
    /// (`fs::park`).
    pub parked: Parked,
    nodes: Mutex<Nodes>,
    /// Serializes copy-ups, which writers do under a shared `layers`.
    copy_lock: Mutex<()>,
    /// Held exclusively to change an upper file's mode, shared to `stat` one,
    /// so the mode `open_upper` lifts briefly is never seen (see there).
    modes: RwLock<()>,
    /// `state.tmp()`, kept like `upper`: copy-ups are written here and renamed
    /// into place, so a half-written copy is never visible in upper (or left
    /// there by a crash).
    tmp: PathBuf,
    /// Bumped by every change; cached listings of older generations are stale.
    generation: AtomicU64,
    /// Bumped by every write or change through the mount (`touch`,
    /// `changed`): how the daemon tells it is idle (`daemon::follow`).
    writes: AtomicU64,
    /// When a request last changed it, in nanoseconds since the epoch (0:
    /// not since it was opened): what `gitfold list` shows as its last
    /// change while its counts, and the time they hold, are out of date. Not
    /// the mount's own changes (a base moved, files dropped).
    last_write: AtomicU64,
    listings: Mutex<HashMap<u64, (u64, Arc<Listing>)>>,
    /// Being removed (`Workspaces::remove`): the sync thread leaves it alone.
    pub removing: AtomicBool,
    /// Paths of upper files written since the last check for ones identical to
    /// the base again (see `rebase`).
    touched: Mutex<HashSet<Vec<u8>>>,
    /// Paths given their private inode after a modifying request on their
    /// shared one, for the rest of the mount (`fs::shared`).
    demoted: Mutex<HashSet<Vec<u8>>>,
    /// Upper files a rebase left to drop once checked identical to the new
    /// base, in order (persisted in `drops`; see `rebase`).
    drops: Mutex<rebase::Drops>,
    /// The files read, if recorded (see `reads`).
    reads: Mutex<Option<reads::Reads>>,
    /// What tells its branch's own commits from gitfold's moves of it
    /// (`rebase`): where its own commits start (`refs/gitfold-base/<branch>`,
    /// if set) as last seen with the base at the tip. The outer `None`: not
    /// seen yet (before the first sync, which sees no step).
    last_recorded_base: Mutex<Option<Option<ObjectId>>>,
    /// Where its branch's commit steps go (the conflict notices), if anywhere.
    commits: Option<mpsc::Sender<Step>>,
}

/// The lower layer and how upper overrides it.
struct Layers {
    base: ObjectId,
    base_tree: u32,
    /// Whiteouts and opaque markers.
    markers: Markers,
    times: Times,
}

/// A directory listing: the directory's path and its merged entries with their
/// readdir offsets, in offset order (see `offsets`). Entries carry no local ids:
/// nodes are claimed only for entries the kernel actually receives (see `nodes`).
pub struct Listing {
    dir: Vec<u8>,
    pub entries: Vec<offsets::Entry<ListEntry>>,
}

/// A listing entry. Upper entries are stat-ed when served, not when listed, so
/// writes into a file don't invalidate its directory's cached listing.
pub enum ListEntry {
    Upper,
    LowerDir,
    LowerFile(u32),
}

/// One page of a listing being served by `Workspace::page`, with `layers` held.
pub struct Page<'a> {
    ws: &'a Workspace,
    layers: &'a Layers,
    parent: u64,
    pub listing: Arc<Listing>,
}

impl Page<'_> {
    /// Claims the node for an entry sent in a readdirplus reply (one counted
    /// reference; `give_back` it if the entry didn't fit).
    pub fn claim(&self, name: &[u8]) -> u64 {
        self.ws
            .nodes
            .lock()
            .claim(self.parent, name, &self.listing.dir)
    }

    pub fn give_back(&self, local: u64) {
        self.ws.nodes.lock().forget(local, 1);
    }

    /// The local id of an entry, for plain readdir (not counted).
    pub fn peek(&self, name: &[u8]) -> u64 {
        self.ws
            .nodes
            .lock()
            .peek(self.parent, name, &self.listing.dir)
    }

    /// Whether entry `name`, with object `obj`, may have a shared inode (see
    /// `Workspace::shareable`): its file id if so.
    pub fn shareable(&self, name: &[u8], obj: &Obj) -> Option<u32> {
        let path = || join(&self.listing.dir, name);
        self.ws.shareable(self.parent, name, path, obj)
    }

    /// The listed directory's path.
    pub fn dir(&self) -> &[u8] {
        &self.listing.dir
    }

    pub fn obj(&self, name: &[u8], entry: &ListEntry) -> Result<Obj, Errno> {
        Ok(match entry {
            ListEntry::Upper => {
                let path = self.ws.upper_path(&join(&self.listing.dir, name));
                Obj::Upper(self.ws.upper_meta(&path)?)
            }
            ListEntry::LowerDir => Obj::LowerDir {
                stamp: self.stamp(name),
            },
            ListEntry::LowerFile(file_id) => Obj::LowerFile {
                file_id: *file_id,
                stamp: self.stamp(name),
            },
        })
    }

    /// The stamp of the lower entry `name` of the listed directory, if any.
    fn stamp(&self, name: &[u8]) -> Option<Stamp> {
        (!self.layers.times.is_empty())
            .then(|| self.layers.times.get(&join(&self.listing.dir, name)))
            .flatten()
    }

    /// The kernel has read the listing to the end; drop it from the cache.
    pub fn done(&self) {
        self.ws.listings.lock().remove(&self.parent);
    }
}

/// What a read of node `local` needs.
pub enum Read {
    /// Bytes read from the upper file.
    Upper(Vec<u8>),
    /// Unchanged content: the caller reads (and caches) this file id.
    Lower(u32),
}

impl Workspace {
    /// Opens the workspace stored in `state`, creating it at `new_base` if new.
    /// Without its task folder: only one served under the mount gets it
    /// (`with_task_folder`).
    pub fn open(
        store: &Store,
        state: StateDir,
        new_base: Option<git::Commit>,
    ) -> Result<Workspace> {
        let created = new_base.is_some();
        let base = match new_base {
            Some(base) => base,
            None => state.read_base()?,
        };
        // Loaded first (a partial clone fetches): a failed open leaves no state.
        let base_tree = store.load_tree(base.tree)?;
        let upper = state.upper();
        fs::create_dir_all(&upper).with_context(|| format!("creating {}", upper.display()))?;
        if created {
            state::write_branch(&state.dir, &state.branch)?;
            // Written last: its presence means "workspace exists".
            state.write_base(&base.id)?;
        }
        let layers = Layers {
            base: base.id,
            base_tree,
            markers: Markers::open(&state.markers())?,
            times: Times::open(&state.times())?,
        };
        // Copy-ups a crash interrupted; their target was never replaced.
        let tmp = state.tmp();
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        // The registration's directory name is deterministic, so the `.git`
        // file can be written before the workspace exists.
        let gitfile = format!("gitdir: {}\n", state.admin.display()).into_bytes();
        let drops = rebase::read_drops(&state.drops())?;
        let parked = Parked::new(
            format!("workspace {}", state.branch),
            format!("p {}", state.branch),
        );
        Ok(Workspace {
            upper,
            task: None,
            state,
            pinned: Mutex::new(None),
            rebase_failed: AtomicBool::new(true),
            gitfile: Arc::new(gitfile),
            layers: RwLock::new(layers),
            waits: Waits::default(),
            parked,
            nodes: Mutex::new(Nodes::default()),
            copy_lock: Mutex::new(()),
            modes: RwLock::new(()),
            tmp,
            generation: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            last_write: AtomicU64::new(0),
            listings: Mutex::new(HashMap::new()),
            removing: AtomicBool::new(false),
            touched: Mutex::new(HashSet::new()),
            demoted: Mutex::new(HashSet::new()),
            drops: Mutex::new(drops),
            reads: Mutex::new(None),
            last_recorded_base: Mutex::new(None),
            commits: None,
        })
    }

    /// Sends its branch's commit steps to `commits` (see `rebase`).
    pub fn with_commits(mut self, commits: Option<mpsc::Sender<Step>>) -> Workspace {
        self.commits = commits;
        self
    }

    /// Gives it its task folder, as one served under the mount: none, with a
    /// warning, where it can't have one (see `task_folder`).
    pub fn with_task_folder(mut self, store: &Store) -> Workspace {
        let base_tree = self.layers.get_mut().base_tree;
        self.task = task_folder(store, base_tree, &self.state);
        self
    }

    /// Whether `name` in directory `parent` is virtual (`.git`, the task folder's
    /// link): not created, removed or renamed through the mount.
    fn is_virtual(&self, parent: u64, name: &[u8]) -> bool {
        parent == 0 && (name == b".git" || self.task_name() == Some(name))
    }

    /// The name of the task folder's link in the root, if it has one.
    pub fn task_name(&self) -> Option<&[u8]> {
        self.task.as_ref().map(|t| t.name.as_slice())
    }

    /// The task folder's link target: its directory.
    pub fn task_target(&self) -> Option<&[u8]> {
        self.task.as_ref().map(|t| t.dir.as_os_str().as_bytes())
    }

    /// How many writes and changes were made in it (see `writes`).
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    /// When a request last changed it, if one did since it was opened.
    pub fn last_write(&self) -> Option<std::time::SystemTime> {
        match self.last_write.load(Ordering::Relaxed) {
            0 => None,
            nanos => {
                Some(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(nanos))
            }
        }
    }

    /// A request changed it now (see `last_write`).
    fn wrote(&self) {
        let now = std::time::SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH);
        let nanos = now.map_or(0, |d| d.as_nanos() as u64);
        self.last_write.store(nanos, Ordering::Relaxed);
    }

    /// The base commit and its tree.
    pub fn base(&self) -> (ObjectId, u32) {
        let layers = self.shared();
        (layers.base, layers.base_tree)
    }

    fn upper_path(&self, path: &[u8]) -> PathBuf {
        state::upper_path(&self.upper, path)
    }

    /// The path of node `local`. Callers that act on the result hold `layers`,
    /// so a concurrent rename can't change what it names.
    fn path(&self, local: u64) -> Result<Vec<u8>, Errno> {
        self.nodes.lock().path(local).ok_or(Errno::ENOENT)
    }

    fn lower(store: &Store, layers: &Layers, path: &[u8]) -> Option<Lower> {
        store.entry_at(layers.base_tree, path)
    }

    /// Whether the lower entry at `path` is hidden by a whiteout or an opaque
    /// ancestor.
    fn lower_hidden(layers: &Layers, path: &[u8]) -> bool {
        hidden(&layers.markers.whiteouts, &layers.markers.opaque, path)
    }

    /// The lower entry at `path`, unless hidden.
    fn visible_lower(&self, store: &Store, layers: &Layers, path: &[u8]) -> Option<Lower> {
        if Self::lower_hidden(layers, path) {
            return None;
        }
        Self::lower(store, layers, path)
    }

    /// `lstat` of an upper file, never seeing a mode `open_upper` lifted.
    fn upper_meta(&self, path: &Path) -> io::Result<Metadata> {
        let _modes = self.modes.read();
        fs::symlink_metadata(path)
    }

    fn resolve_in(&self, store: &Store, layers: &Layers, path: &[u8]) -> Result<Obj, Errno> {
        match self.upper_meta(&self.upper_path(path)) {
            Ok(meta) => return Ok(Obj::Upper(meta)),
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Err(Errno::ENOENT),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match self.visible_lower(store, layers, path) {
            Some(Lower::Tree(_) | Lower::Gitlink) => Ok(Obj::LowerDir {
                stamp: layers.times.get(path),
            }),
            Some(Lower::File(file_id)) => Ok(Obj::LowerFile {
                file_id,
                stamp: layers.times.get(path),
            }),
            None => Err(Errno::ENOENT),
        }
    }

    /// The object of node `local` (0: the workspace directory).
    pub fn resolve_local(&self, store: &Store, local: u64) -> Result<Obj, Errno> {
        // The root is its upper directory, which no change renames: read
        // without the lock, so listing the workspaces (on a request thread,
        // not inline: it can't park) doesn't wait for one. (Only if it can't
        // be read, resolved as any node.)
        if local == 0
            && let Ok(meta) = self.upper_meta(&self.upper_path(b""))
        {
            return Ok(Obj::Upper(meta));
        }
        let layers = self.read_or_park()?;
        let path = self.path(local)?;
        self.resolve_in(store, &layers, &path)
    }

    /// Looks up `name` in directory `parent` (the adapter answers the root's
    /// `.git`); returns its object and either its shared inode (`share(file
    /// id, directory path)` says which, for a file that may have one:
    /// `fs::shared`) or its local id, with the kernel's reference counted.
    pub fn lookup(
        &self,
        store: &Store,
        parent: u64,
        name: &[u8],
        share: Option<ShareFn>,
    ) -> Result<(Found, Obj), Errno> {
        let layers = self.read_or_park()?;
        let dir = self.path(parent)?;
        let path = join(&dir, name);
        let obj = self.resolve_in(store, &layers, &path)?;
        let mut demoted = false;
        if let Some(share) = share
            && let Some(file_id) = self.shareable(parent, name, || path.clone(), &obj)
        {
            match share(file_id, &dir) {
                Share::Shared(ino) => return Ok((Found::Shared(ino), obj)),
                Share::Demote => demoted = self.demoted.lock().insert(path),
                Share::Private => {}
            }
        }
        let local = self.nodes.lock().claim(parent, name, &dir);
        let found = if demoted {
            Found::Demoted(local)
        } else {
            Found::Node(local)
        };
        Ok((found, obj))
    }

    /// What the kernel holds for `name` in directory `parent`, for a request
    /// that would unlink or replace it (`fs::shared`). Every entry the kernel
    /// looked up has a node but shared files, so a file without one is held
    /// shared, even if it is no longer shareable (copied up by a directory
    /// rename or a base move since): `ino(file id, directory path)` says
    /// which shared inode it is while it still is.
    pub fn held(
        &self,
        store: &Store,
        parent: u64,
        name: &[u8],
        ino: impl FnOnce(u32, &[u8]) -> Option<u64>,
    ) -> Result<Held, Errno> {
        // Virtual names have no node, nor a shared inode.
        if self.is_virtual(parent, name) || self.nodes.lock().existing(parent, name).is_some() {
            return Ok(Held::Node);
        }
        let layers = self.read_or_park()?;
        let dir = self.path(parent)?;
        let path = join(&dir, name);
        let file = match self.resolve_in(store, &layers, &path) {
            Ok(obj @ Obj::LowerFile { .. }) => obj,
            Ok(Obj::Upper(meta)) if meta.is_file() => Obj::Upper(meta),
            _ => return Ok(Held::Node), // or nothing: the request itself answers
        };
        Ok(self
            .shareable(parent, name, || path, &file)
            .and_then(|file_id| ino(file_id, &dir))
            .map_or(Held::WasShared, Held::Shared))
    }

    /// The file id of `name` in `parent` (path `path()`), object `obj`, if it
    /// may have a shared inode: a file unchanged from the base (lower, not
    /// stamped by a rebase), not demoted, and without a node (the kernel
    /// holding its private inode).
    fn shareable(
        &self,
        parent: u64,
        name: &[u8],
        path: impl FnOnce() -> Vec<u8>,
        obj: &Obj,
    ) -> Option<u32> {
        let Obj::LowerFile {
            file_id,
            stamp: None,
        } = obj
        else {
            return None;
        };
        if self.nodes.lock().existing(parent, name).is_some() {
            return None;
        }
        let demoted = self.demoted.lock();
        (demoted.is_empty() || !demoted.contains(&path())).then_some(*file_id)
    }

    /// Serves one page of directory `local`'s listing: `f` runs with `layers`
    /// held (shared), so no mutation can interleave between building or reusing
    /// the listing, claiming nodes for its entries and stat-ing them. Without
    /// that, an `rm x` racing a readdirplus could hand the kernel a fresh node for
    /// the deleted `x`, cached for a year.
    ///
    /// The kernel reads a directory in pages of a few dozen entries, so the
    /// listing is built once and cached until `Page::done` (when a request starts
    /// past its end) or a structural change; rebuilding it per page made a
    /// 7.5k-entry directory quadratic.
    pub fn page<R>(
        &self,
        store: &Store,
        local: u64,
        f: impl FnOnce(&Page) -> R,
    ) -> Result<R, Errno> {
        let layers = self.read_or_park()?;
        // Read before building: a copy-up (which runs under the read lock too)
        // finishing mid-build bumps it, so that listing is cached as stale.
        let generation = self.generation.load(Ordering::Acquire);
        let cached = self.listings.lock().get(&local).cloned();
        let listing = match cached {
            Some((g, listing)) if g == generation => listing,
            _ => {
                let dir = self.path(local)?;
                let entries = offsets::order(self.entries(store, &layers, &dir)?);
                let listing = Arc::new(Listing { dir, entries });
                self.listings
                    .lock()
                    .insert(local, (generation, listing.clone()));
                listing
            }
        };
        Ok(f(&Page {
            ws: self,
            layers: &layers,
            parent: local,
            listing,
        }))
    }

    /// The merged entries of directory `path`, in no particular order.
    fn entries(
        &self,
        store: &Store,
        layers: &Layers,
        path: &[u8],
    ) -> Result<Vec<(Vec<u8>, ListEntry)>, Errno> {
        if !self.resolve_in(store, layers, path)?.is_dir() {
            return Err(Errno::ENOTDIR);
        }
        // Upper entries win; lower ones come straight from the tree table, without
        // a stat or a path walk each.
        let mut entries: Vec<(Vec<u8>, ListEntry)> = Vec::new();
        match fs::read_dir(self.upper_path(path)) {
            Ok(dir) => entries.extend(
                dir.flatten()
                    .map(|e| (e.file_name().as_bytes().to_vec(), ListEntry::Upper)),
            ),
            Err(e) if not_found(&e) => {}
            Err(e) => return Err(e.into()),
        }
        let upper_names: HashSet<Vec<u8>> = entries.iter().map(|(n, _)| n.clone()).collect();
        if !layers.markers.opaque.contains(path)
            && let Some(Lower::Tree(tree)) = self.visible_lower(store, layers, path)
        {
            let table = store.tree(tree);
            let check_whiteouts = !layers.markers.whiteouts.is_empty();
            for e in table.entries() {
                let name = table.name(e);
                if upper_names.contains(name)
                    || (check_whiteouts && layers.markers.whiteouts.contains(&join(path, name)))
                {
                    continue;
                }
                let entry = if e.is_dir() {
                    ListEntry::LowerDir
                } else {
                    ListEntry::LowerFile(e.id)
                };
                entries.push((name.to_vec(), entry));
            }
        }
        Ok(entries)
    }

    /// Invalidates cached listings. Called after every structural change (an
    /// entry created, removed or renamed, or a lower file copied up) after the
    /// change and while still holding `layers` (exclusively, except for copy-up):
    /// invalidating first would let a concurrent readdir cache the old listing
    /// as current. Writes into an upper file don't need it: listings re-stat
    /// upper entries when serving them.
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.listings.lock().clear();
    }

    /// A change `touch` announced was made, or failed part way: counted
    /// again, so that counts worked out in between (`daemon::counts`) don't
    /// pass for current.
    fn written(&self) {
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    fn touch(&self, path: &[u8]) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.wrote();
        let mut touched = self.touched.lock();
        if !touched.contains(path) {
            touched.insert(path.to_vec());
        }
    }

    /// The kernel dropped `n` references to `local`.
    pub fn forget(&self, local: u64, n: u64) {
        self.nodes.lock().forget(local, n);
    }

    /// Reads node `local`: upper bytes directly, or the lower file id for the
    /// caller's cache. Holds `layers` throughout, so a concurrent rename can't
    /// substitute another file's bytes (which the kernel would then cache).
    pub fn read(&self, store: &Store, local: u64, offset: u64, size: u32) -> Result<Read, Errno> {
        let layers = self.read_or_park()?;
        let path = self.path(local)?;
        match self.resolve_in(store, &layers, &path)? {
            Obj::Upper(meta) if meta.is_file() => {
                let file = self.open_upper(&self.upper_path(&path), false)?;
                let mut buf = vec![0; size as usize];
                let mut done = 0;
                while done < buf.len() {
                    match file.read_at(&mut buf[done..], offset + done as u64)? {
                        0 => break,
                        n => done += n,
                    }
                }
                buf.truncate(done);
                Ok(Read::Upper(buf))
            }
            Obj::LowerFile { file_id, .. } => Ok(Read::Lower(file_id)),
            _ => Err(Errno::EISDIR),
        }
    }

    /// The target of symlink `local` (upper bytes, or the lower file id).
    pub fn readlink(&self, store: &Store, local: u64) -> Result<Read, Errno> {
        let layers = self.read_or_park()?;
        let path = self.path(local)?;
        match self.resolve_in(store, &layers, &path)? {
            Obj::Upper(_) => {
                let target = fs::read_link(self.upper_path(&path))?;
                Ok(Read::Upper(target.as_os_str().as_bytes().to_vec()))
            }
            Obj::LowerFile { file_id, .. } => Ok(Read::Lower(file_id)),
            Obj::LowerDir { .. } => Err(Errno::EINVAL),
        }
    }
}

impl Workspace {
    /// Copies this open workspace's state into `dst` (see `copy_state_dir`),
    /// with every write through the mount held off meanwhile.
    pub fn copy_state(&self, dst: &Path) -> Result<()> {
        let mut layers = self.exclusive();
        // Copy-ups write under a shared `layers`; none is half-done now.
        layers.times.save()?;
        layers.markers.sync()?;
        state::fork::copy_state_dir(&self.state, dst)
    }
}

/// The task folder a workspace served under the mount links to (see
/// `state::task`), set up; none, with a warning, where it can't have one.
/// None if its base tracks a path of the folder's name or upper has one, or if
/// the folder couldn't be made.
fn task_folder(store: &Store, base_tree: u32, state: &StateDir) -> Option<TaskDir> {
    let (common_dir, branch) = (&state.common_dir, &state.branch);
    let task = TaskDir::of(common_dir, branch);
    let shown = String::from_utf8_lossy(&task.name).into_owned();
    if store.tree(base_tree).find(&task.name).is_some() {
        log::warn!(
            "workspace {branch}: no task folder: its base tracks {shown} (set gitfold.taskDir)"
        );
        return None;
    }
    if fs::symlink_metadata(state::upper_path(&state.upper(), &task.name)).is_ok() {
        log::warn!(
            "workspace {branch}: no task folder: it has a file {shown} (set gitfold.taskDir)"
        );
        return None;
    }
    match task.prepare(common_dir) {
        Ok(()) => Some(task),
        Err(e) => {
            log::warn!("workspace {branch}: no task folder: {e:#}");
            None
        }
    }
}

/// Brings the stored base of the closed workspace of `branch` up to its branch
/// tip, as opening it does (`state::retire` checks it then).
pub fn catch_up(store: &Store, common_dir: &Path, branch: &str) -> Result<()> {
    Workspace::open(store, StateDir::of(common_dir, branch), None)?.sync(store)
}
