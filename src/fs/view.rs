//! What an inode is: attributes, lookups, directory listings and content,
//! answered from the snapshot and workspace registries and the shared store.

use std::cell::Cell;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::SystemTime;

use fuser::{Errno, FileAttr, FileType, INodeNo};
use gix::objs::tree::EntryKind;
use log::error;

use super::Core;
use super::content::Loaded;
use super::offsets;
use super::shared::{Share, ShareFn};
use super::views::{Item, ViewDir};
use super::workspace::{Found, GITFILE_LOCAL, Obj, Read, TASKLINK_LOCAL, Workspace};
use super::workspaces::Slot;
use crate::git;
use crate::inode::{self, Ino};
use crate::store::FileRec;

fn decode(ino: u64) -> Result<Ino, Errno> {
    inode::decode(ino).ok_or(Errno::ENOENT)
}

/// What a workspace inode refers to.
pub(super) enum WsNode {
    /// A namespace directory (full path, e.g. `feature`).
    Namespace(String),
    GitFile(Arc<Workspace>),
    /// The symlink to the task folder, in the workspace root.
    TaskLink(Arc<Workspace>),
    /// A file or directory; local 0 is the workspace root.
    Entry(Arc<Workspace>, u64),
}

/// Content for a read: a whole file, just the requested range, or a blob:
/// cached whole under an inode (the first), loaded unless cached (its file id).
pub(super) enum Content {
    Whole(Arc<Vec<u8>>),
    Range(Vec<u8>),
    Blob(u64, u32),
}

/// A blob's content.
pub(super) fn load_blob(oid: gix::ObjectId) -> Loaded {
    let data = git::read_blob(oid).map_err(|e| {
        error!("reading blob {oid}: {e:#}");
        Errno::EIO
    })?;
    Ok(Arc::new(data))
}

impl Core {
    fn make_attr(
        &self,
        ino: u64,
        kind: FileType,
        perm: u16,
        size: u64,
        time: SystemTime,
    ) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: self.stat.uid,
            gid: self.stat.gid,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        }
    }

    /// Attributes of a stored file. Read-only ones (snapshots) drop the write
    /// bits, so access checks agree with the EROFS that writes get.
    fn file_attr(&self, ino: u64, file_id: u32, writable: bool) -> Result<FileAttr, Errno> {
        let f = self.store.file(file_id).ok_or(Errno::ENOENT)?;
        let kind = if f.kind == EntryKind::Link {
            FileType::Symlink
        } else {
            FileType::RegularFile
        };
        let perm = match kind {
            FileType::RegularFile if !writable => f.perm() & !0o222,
            _ => f.perm(),
        };
        Ok(self.make_attr(ino, kind, perm, f.size, inode::file_time()))
    }

    /// Attributes of a workspace entry.
    pub(super) fn obj_attr(&self, ino: u64, obj: &Obj) -> Result<FileAttr, Errno> {
        match obj {
            Obj::Upper(meta) => {
                let ft = meta.file_type();
                let kind = if ft.is_dir() {
                    FileType::Directory
                } else if ft.is_symlink() {
                    FileType::Symlink
                } else {
                    FileType::RegularFile
                };
                let mut attr = self.make_attr(
                    ino,
                    kind,
                    (meta.mode() & 0o7777) as u16,
                    meta.len(),
                    inode::ctime(meta),
                );
                attr.mtime = meta.modified().unwrap_or(attr.mtime);
                attr.atime = meta.accessed().unwrap_or(attr.atime);
                Ok(attr)
            }
            Obj::LowerDir => {
                Ok(self.make_attr(ino, FileType::Directory, 0o755, 0, inode::file_time()))
            }
            Obj::LowerFile { file_id, stamp } => {
                let mut attr = self.file_attr(ino, *file_id, true)?;
                if let Some(stamp) = stamp {
                    (attr.atime, attr.mtime, attr.ctime) = (stamp.mtime, stamp.mtime, stamp.ctime);
                }
                Ok(attr)
            }
        }
    }

    /// mtime of the root and namespace directories, whose listings grow. Still
    /// needed besides the invalidation (`names`): a listing in flight when a
    /// name was added can be cached after it; the new mtime drops it.
    fn names_mtime(&self) -> SystemTime {
        (self.snapshots.root_mtime().max(self.workspaces.mtime())).max(self.views.mtime())
    }

    pub(super) fn ws_node(&self, slot: u32, local: u64) -> Result<WsNode, Errno> {
        Ok(match (self.workspaces.get(slot)?, local) {
            (Slot::Namespace(path), 0) => WsNode::Namespace(path),
            (Slot::Namespace(_), _) => return Err(Errno::ENOENT),
            (Slot::Workspace(ws), GITFILE_LOCAL) => WsNode::GitFile(ws),
            (Slot::Workspace(ws), TASKLINK_LOCAL) if ws.task_name().is_some() => {
                WsNode::TaskLink(ws)
            }
            (Slot::Workspace(ws), local) => WsNode::Entry(ws, local),
        })
    }

    /// Attributes of a negative lookup reply: inode 0 means "no such name".
    pub(super) fn negative_attr(&self) -> FileAttr {
        self.make_attr(0, FileType::RegularFile, 0, 0, inode::file_time())
    }

    /// Whether `ino` is the root or a namespace directory: one whose names are
    /// added by lookups (see `names`).
    pub(super) fn is_names_dir(&self, ino: u64) -> bool {
        match inode::decode(ino) {
            Some(Ino::Root) => true,
            Some(Ino::Ws { slot, local: 0 }) => self.workspaces.is_namespace(slot),
            _ => false,
        }
    }

    /// The root and every namespace directory (`Workspaces::names_dirs`).
    pub(super) fn names_dirs(&self) -> Vec<u64> {
        self.workspaces.names_dirs()
    }

    /// How many names the root and namespace directories hold together; only
    /// grows, so a change means a lookup added one.
    pub(super) fn name_count(&self) -> usize {
        self.snapshots.name_count() + self.workspaces.len() + self.views.len()
    }

    pub(super) fn attr(&self, ino: u64) -> Result<FileAttr, Errno> {
        let time = inode::file_time();
        match decode(ino)? {
            Ino::Root => Ok(self.make_attr(ino, FileType::Directory, 0o555, 0, self.names_mtime())),
            Ino::Dir { slot, dir } => {
                self.snapshots.dir_rec(slot, dir)?;
                Ok(self.make_attr(ino, FileType::Directory, 0o555, 0, time))
            }
            Ino::GitFile { slot } => {
                let size = self.snapshots.get(slot)?.gitfile.len() as u64;
                Ok(self.make_attr(ino, FileType::RegularFile, 0o444, size, time))
            }
            Ino::File(id) => self.file_attr(ino, id, false),
            // As a workspace's unchanged lower file (`obj_attr`).
            Ino::Shared => self.file_attr(ino, self.shared_file(ino)?, true),
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::Namespace(_) => {
                    Ok(self.make_attr(ino, FileType::Directory, 0o555, 0, self.names_mtime()))
                }
                WsNode::GitFile(ws) => {
                    let size = ws.gitfile.len() as u64;
                    Ok(self.make_attr(ino, FileType::RegularFile, 0o444, size, time))
                }
                WsNode::TaskLink(ws) => {
                    let size = ws.task_target().unwrap_or_default().len() as u64;
                    Ok(self.make_attr(ino, FileType::Symlink, 0o777, size, time))
                }
                WsNode::Entry(ws, local) => {
                    let obj = ws.resolve_local(&self.store, local)?;
                    self.obj_attr(ino, &obj)
                }
            },
            Ino::View { slot, local } => {
                let item = self.views.get(slot)?.get(&self.store, local)?;
                self.view_attr(ino, &item)
            }
        }
    }

    /// Attributes of a view's entry: read-only.
    fn view_attr(&self, ino: u64, item: &Item) -> Result<FileAttr, Errno> {
        Ok(match item {
            Item::Dir(time) => self.make_attr(ino, FileType::Directory, 0o555, 0, *time),
            Item::Summary(data, time) => {
                let size = data.len() as u64;
                self.make_attr(ino, FileType::RegularFile, 0o444, size, *time)
            }
            Item::File(id, time) => {
                let mut attr = self.file_attr(ino, *id, false)?;
                (attr.atime, attr.mtime, attr.ctime) = (*time, *time, *time);
                attr
            }
        })
    }

    pub(super) fn is_file(&self, ino: INodeNo) -> Result<bool, Errno> {
        Ok(self.attr(ino.0)?.kind != FileType::Directory)
    }

    /// Resolves a name below the mount root (a full path for names in
    /// namespaces), opening it if `open` (`Workspaces::resolve`).
    fn resolve_name(&self, path: &[u8], open: bool) -> Result<u64, Errno> {
        let path = std::str::from_utf8(path).map_err(|_| Errno::ENOENT)?;
        self.workspaces
            .resolve(&self.store, &self.snapshots, &self.views, path, open)
    }

    /// Attributes of `name` in directory `parent`. Without `open`,
    /// `WOULD_OPEN` where the name would be opened (`Workspaces::resolve`).
    /// `pid`: the task asking (see `fs::shared`).
    pub(super) fn lookup_attr(
        &self,
        parent: INodeNo,
        name: &[u8],
        open: bool,
        pid: u32,
    ) -> Result<FileAttr, Errno> {
        if let Ino::Ws { slot, local } = decode(parent.0)?
            && let WsNode::Entry(ws, _) = self.ws_node(slot, local)?
            && !(local == 0 && (name == b".git" || ws.task_name() == Some(name)))
        {
            let demoted = Cell::new(false);
            let share = |file_id, dir: &[u8]| {
                let share = self.shared.lookup(&self.store, pid, file_id, dir, name);
                demoted.set(matches!(share, Share::Demote));
                share
            };
            let share: Option<ShareFn> = self.share_inodes.then_some(&share);
            // The lookup already resolved the entry; `attr` would do it again.
            let found = ws.lookup(&self.store, local, name, share);
            if demoted.get() {
                self.after_demotion(parent.0, name);
            }
            return match found? {
                (Found::Shared(ino), obj) => self.obj_attr(ino, &obj),
                (Found::Node(child), obj) => {
                    let attr = self.obj_attr(inode::ws(slot, child), &obj);
                    if attr.is_err() {
                        ws.forget(child, 1); // the kernel gets no reference
                    }
                    attr
                }
            };
        }
        if let Ino::View { slot, local } = decode(parent.0)? {
            // Counts the kernel's reference, as for workspaces.
            let view = self.views.get(slot)?;
            let (child, item) = view.lookup(&self.store, local, name)?;
            let attr = self.view_attr(inode::view(slot, child), &item);
            if attr.is_err() {
                view.forget(child, 1); // the kernel gets no reference
            }
            return attr;
        }
        self.attr(self.lookup_ino(parent, name, open)?)
    }

    fn lookup_ino(&self, parent: INodeNo, name: &[u8], open: bool) -> Result<u64, Errno> {
        match decode(parent.0)? {
            Ino::Root => self.resolve_name(name, open),
            Ino::Dir { slot, dir } => {
                let rec = self.snapshots.dir_rec(slot, dir)?;
                if dir == 0 && name == b".git" {
                    return Ok(inode::gitfile(slot));
                }
                let table = self.store.tree(rec.tree);
                let e = table.find(name).ok_or(Errno::ENOENT)?;
                Ok(rec.child_ino(slot, e))
            }
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::Namespace(prefix) => {
                    self.resolve_name(&[prefix.as_bytes(), b"/", name].concat(), open)
                }
                WsNode::Entry(_, 0) if name == b".git" => Ok(inode::ws(slot, GITFILE_LOCAL)),
                WsNode::Entry(ws, 0) if ws.task_name() == Some(name) => {
                    Ok(inode::ws(slot, TASKLINK_LOCAL))
                }
                // Workspace entries are looked up (and their nodes claimed) only by
                // `lookup_attr`.
                WsNode::Entry(..) => Err(Errno::EIO),
                WsNode::GitFile(_) | WsNode::TaskLink(_) => Err(Errno::ENOTDIR),
            },
            _ => Err(Errno::ENOTDIR),
        }
    }

    /// Calls `emit(next_offset, ino, name, attr)` for the entries of directory
    /// `ino` (including `.` and `..`) after `offset`, until it returns true
    /// (reply buffer full). With
    /// `plus` (readdirplus), each workspace entry the kernel receives counts as a
    /// lookup.
    pub(super) fn for_each_entry(
        &self,
        ino: INodeNo,
        offset: u64,
        plus: bool,
        emit: impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<(), Errno> {
        let dots = [(ino.0, &b"."[..]), (inode::ROOT, &b".."[..])];
        match decode(ino.0)? {
            Ino::Root => self.emit_names("", ino.0, offset, emit),
            Ino::Dir { slot, dir } => {
                let rec = self.snapshots.dir_rec(slot, dir)?;
                let table = self.store.tree(rec.tree);
                let entries =
                    (table.entries().iter()).map(|e| (rec.child_ino(slot, e), table.name(e)));
                let gitfile = (dir == 0).then(|| (inode::gitfile(slot), &b".git"[..]));
                self.emit_entries(dots.into_iter().chain(entries).chain(gitfile), offset, emit)
            }
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::Namespace(prefix) => self.emit_names(&prefix, ino.0, offset, emit),
                WsNode::Entry(ws, _) => self.emit_ws(&ws, slot, local, offset, plus, emit),
                WsNode::GitFile(_) | WsNode::TaskLink(_) => Err(Errno::ENOTDIR),
            },
            Ino::View { slot, local } => {
                let view = self.views.get(slot)?;
                self.emit_view(&view, local, offset, plus, emit)
            }
            _ => Err(Errno::ENOTDIR),
        }
    }

    /// Lists a view's directory `local`: `.`, `..` and its entries (at the
    /// view's root, its summary among them).
    fn emit_view(
        &self,
        view: &ViewDir,
        local: u64,
        offset: u64,
        plus: bool,
        mut emit: impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<(), Errno> {
        let ino = |local: u64| inode::view(view.slot, local);
        let listing = view.listing(&self.store, local)?;
        if offset >= end(&listing.entries, offsets::DOTDOT) {
            // The kernel's closing request past the end.
            view.listed(local);
            return Ok(());
        }
        if self.emit_fixed(&dots(ino(local)), offset, &mut emit)? {
            return Ok(());
        }
        for (off, name, obj) in offsets::after(&listing.entries, offset) {
            let (child, item) = view.entry(&listing, local, name, obj, plus);
            let full = self
                .view_attr(ino(child), &item)
                .map(|attr| emit(*off, ino(child), name, attr));
            if !matches!(full, Ok(false)) {
                if plus {
                    view.forget(child, 1);
                }
                return full.map(drop);
            }
        }
        Ok(())
    }

    /// Lists the root or a namespace directory: snapshots, workspaces and
    /// namespaces directly below `prefix`.
    fn emit_names(
        &self,
        prefix: &str,
        dot: u64,
        offset: u64,
        mut emit: impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<(), Errno> {
        let mut names = self.snapshots.children(prefix);
        names.extend(self.workspaces.children(prefix));
        names.extend(self.views.children(prefix));
        let names = offsets::order(names.into_iter().map(|(ino, name)| (name, ino)).collect());
        if self.emit_fixed(&dots(dot), offset, &mut emit)? {
            return Ok(());
        }
        for (off, name, ino) in offsets::after(&names, offset) {
            if emit(*off, *ino, name, self.attr(*ino)?) {
                break;
            }
        }
        Ok(())
    }

    fn emit_ws(
        &self,
        ws: &Workspace,
        slot: u32,
        local: u64,
        offset: u64,
        plus: bool,
        mut emit: impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<(), Errno> {
        // `.`, `..` and the root's virtual entries (`.git`, the task link) come
        // first. Their attributes are looked up before `page` takes the
        // workspace lock, as they take it too (parking_lot read locks don't
        // nest while a writer waits), but sent under it: a request that parks
        // there has added nothing to its reply.
        let mut fixed = dots(inode::ws(slot, local)).to_vec();
        if local == 0 {
            fixed.push((offsets::GITFILE, inode::ws(slot, GITFILE_LOCAL), b".git"));
            if let Some(name) = ws.task_name() {
                fixed.push((offsets::TASKLINK, inode::ws(slot, TASKLINK_LOCAL), name));
            }
        }
        let last_fixed = fixed.last().map_or(0, |f| f.0);
        let fixed = fixed
            .into_iter()
            .filter(|f| f.0 > offset)
            .map(|(off, ino, name)| Ok((off, ino, name, self.attr(ino)?)))
            .collect::<Result<Vec<_>, Errno>>()?;
        ws.page(&self.store, local, |page| -> Result<(), Errno> {
            let entries = &page.listing.entries;
            if offset >= end(entries, last_fixed) {
                // The kernel's closing request past the end: it won't page this
                // listing again. (Dropping it after the last full page would make
                // this request rebuild it.)
                page.done();
                return Ok(());
            }
            for (off, ino, name, attr) in fixed {
                if emit(off, ino, name, attr) {
                    return Ok(());
                }
            }
            for (off, name, entry) in offsets::after(entries, offset) {
                let obj = page.obj(name, entry)?;
                // A shared inode, as a lookup would give (`fs::shared`): no node.
                let shared = (self.share_inodes)
                    .then(|| page.shareable(name, &obj))
                    .flatten()
                    .and_then(|file_id| self.shared.ino(&self.store, file_id, page.dir(), name));
                if let Some(ino) = shared {
                    if emit(*off, ino, name, self.obj_attr(ino, &obj)?) {
                        return Ok(());
                    }
                    continue;
                }
                // Readdirplus entries count as kernel references, so the node is
                // claimed (and given back if the entry doesn't fit); plain readdir
                // only needs an id.
                let child = if plus {
                    page.claim(name)
                } else {
                    page.peek(name)
                };
                let ino = inode::ws(slot, child);
                let full = self
                    .obj_attr(ino, &obj)
                    .map(|attr| emit(*off, ino, name, attr));
                if !matches!(full, Ok(false)) {
                    if plus {
                        page.give_back(child);
                    }
                    return full.map(drop);
                }
            }
            Ok(())
        })?
    }

    /// Emits the fixed entries after `offset`, looking up only their
    /// attributes; whether the reply is full.
    fn emit_fixed(
        &self,
        fixed: &[Fixed],
        offset: u64,
        emit: &mut impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<bool, Errno> {
        for &(off, ino, name) in fixed.iter().filter(|f| f.0 > offset) {
            if emit(off, ino, name, self.attr(ino)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn emit_entries<'a>(
        &self,
        entries: impl Iterator<Item = (u64, &'a [u8])>,
        offset: u64,
        mut emit: impl FnMut(u64, u64, &[u8], FileAttr) -> bool,
    ) -> Result<(), Errno> {
        for (i, (ino, name)) in entries.enumerate().skip(offset as usize) {
            if emit(i as u64 + 1, ino, name, self.attr(ino)?) {
                break;
            }
        }
        Ok(())
    }

    /// After `name` in directory `parent` was demoted (`fs::shared`), has the
    /// kernel drop its entry, from another thread: a readdirplus of `parent`
    /// in flight may have read it as shared before, and would then install
    /// the shared inode over the private one, for a year. The invalidation
    /// takes `parent`'s lock exclusively, so it runs after any such listing
    /// (the kernel holds that lock shared across one) and drops what it put
    /// there; the next lookup gets the private inode.
    fn after_demotion(&self, parent: u64, name: &[u8]) {
        let (names, name) = (self.names.clone(), name.to_vec());
        let spawned = std::thread::Builder::new()
            .name("demote".into())
            .spawn(move || names.entry(parent, &name));
        if let Err(e) = spawned {
            error!("invalidating a demoted entry: {e}");
        }
    }

    /// The file shared inode `ino` stands for.
    pub(super) fn shared_file(&self, ino: u64) -> Result<u32, Errno> {
        self.shared.file(ino).ok_or(Errno::ENOENT)
    }

    pub(super) fn file(&self, file_id: u32) -> Result<FileRec, Errno> {
        self.store.file(file_id).ok_or(Errno::ENOENT)
    }

    fn blob(&self, file_id: u32) -> Loaded {
        load_blob(self.file(file_id)?.oid)
    }

    /// Content for reading `size` bytes at `offset`. Immutable content is a
    /// `Blob`, for the caller to read through the content cache; upper
    /// workspace files are read directly.
    pub(super) fn content(&self, ino: INodeNo, offset: u64, size: u32) -> Result<Content, Errno> {
        let cached = |key: u64, file_id: u32| Ok(Content::Blob(key, file_id));
        match decode(ino.0)? {
            Ino::File(id) => cached(ino.0, id),
            Ino::Shared => {
                let id = self.shared_file(ino.0)?;
                cached(inode::file(id), id)
            }
            Ino::GitFile { slot } => Ok(Content::Whole(self.snapshots.get(slot)?.gitfile.clone())),
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::GitFile(ws) => Ok(Content::Whole(ws.gitfile.clone())),
                WsNode::Entry(ws, local) => {
                    match ws.read(&self.store, local, offset, size)? {
                        Read::Upper(data) => Ok(Content::Range(data)),
                        // Keyed like snapshot files, so the cache is shared with them.
                        Read::Lower(file_id) => cached(inode::file(file_id), file_id),
                    }
                }
                _ => Err(Errno::EISDIR),
            },
            Ino::View { slot, local } => match self.views.get(slot)?.get(&self.store, local)? {
                Item::Summary(data, _) => Ok(Content::Whole(data)),
                Item::File(id, _) => cached(inode::file(id), id),
                Item::Dir(_) => Err(Errno::EISDIR),
            },
            _ => Err(Errno::EISDIR),
        }
    }

    /// Target of a symlink.
    pub(super) fn link_target(&self, ino: INodeNo) -> Result<Vec<u8>, Errno> {
        match decode(ino.0)? {
            Ino::File(id) => Ok(self.blob(id)?.to_vec()),
            Ino::View { slot, local } => match self.views.get(slot)?.get(&self.store, local)? {
                Item::File(id, _) => Ok(self.blob(id)?.to_vec()),
                _ => Err(Errno::EINVAL),
            },
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::TaskLink(ws) => Ok(ws.task_target().unwrap_or_default().to_vec()),
                WsNode::Entry(ws, local) => match ws.readlink(&self.store, local)? {
                    Read::Upper(target) => Ok(target),
                    Read::Lower(file_id) => Ok(self.blob(file_id)?.to_vec()),
                },
                _ => Err(Errno::EINVAL),
            },
            _ => Err(Errno::EINVAL),
        }
    }

    /// The workspace and local id of a writable directory or file inode;
    /// everything else is read-only.
    pub(super) fn writable(&self, ino: INodeNo) -> Result<(u32, Arc<Workspace>, u64), Errno> {
        match decode(ino.0)? {
            Ino::Ws { slot, local } => match self.ws_node(slot, local)? {
                WsNode::Entry(ws, local) => Ok((slot, ws, local)),
                WsNode::GitFile(_) | WsNode::TaskLink(_) => Err(Errno::EPERM),
                WsNode::Namespace(_) => Err(Errno::EROFS),
            },
            _ => Err(Errno::EROFS),
        }
    }
}

/// An entry every listing of a directory has, at a fixed offset: offset,
/// inode, name (see `offsets`).
type Fixed<'a> = (u64, u64, &'a [u8]);

/// The offset of a listing's last entry, of those at `entries` or else the
/// last fixed one at `fixed`: a request at or past it is the kernel's closing
/// one.
fn end<T>(entries: &[offsets::Entry<T>], fixed: u64) -> u64 {
    entries.last().map_or(fixed, |e| e.0)
}

/// `.` (directory `dot`) and `..` (listed as the root, as everywhere here).
fn dots(dot: u64) -> [Fixed<'static>; 2] {
    [
        (offsets::DOT, dot, b"."),
        (offsets::DOTDOT, inode::ROOT, b".."),
    ]
}
