//! Content-addressed tables shared by all snapshots and workspaces of a mount.
//!
//! Every git tree is decoded once into a compact table, and every distinct
//! (blob, mode) gets one file id. Snapshots of nearby commits share almost all
//! of both, so an additional snapshot costs only its changed trees plus a small
//! per-directory array (`DirRec`).

use std::cmp::Ordering;
use std::sync::atomic::Ordering as AtomicOrdering;

use anyhow::Result;
use gix::ObjectId;
use gix::hashtable::hash_table::HashTable;
use gix::objs::tree::EntryKind;
use parking_lot::RwLock;
use rayon::prelude::*;

use crate::append::{AppendVec, View};
use crate::git;
use crate::git::index::IndexWriter;
use crate::git::promisor;
use crate::inode;

/// Tree id of an empty table, used for submodules.
pub const EMPTY_TREE: u32 = 0;

#[derive(Clone, Copy)]
pub struct FileRec {
    pub oid: ObjectId,
    pub size: u64,
    pub kind: EntryKind,
}

impl FileRec {
    /// Permission bits as shown in the mount (and given to copied-up files).
    pub fn perm(&self) -> u16 {
        match self.kind {
            EntryKind::BlobExecutable => 0o755,
            EntryKind::Link => 0o777,
            _ => 0o644,
        }
    }
}

/// One tree entry. 16 bytes; the name lives in the table's name buffer.
#[derive(Clone, Copy)]
pub struct TEntry {
    name_off: u32,
    name_len: u16,
    pub kind: EntryKind,
    /// Child tree id for trees, file id otherwise (submodules: gitlink commit).
    pub id: u32,
    /// For trees and submodules: position among this table's subdirectories.
    pub ord: u32,
}

impl TEntry {
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, EntryKind::Tree | EntryKind::Commit)
    }
}

pub struct TreeTable {
    /// Sorted in git tree order (directories compare as `name/`), which makes a
    /// depth-first walk produce paths in index order.
    entries: Box<[TEntry]>,
    /// The entries' names, in the tree object's order (not `entries`'): only
    /// reached through each entry's offset and length.
    names: Box<[u8]>,
    /// The tree object's id (for the index's cache tree).
    oid: ObjectId,
    /// Index entries below this tree (files, symlinks and submodules).
    index_entries: u32,
    /// Whether the tree object was stored strictly in this order (no entry out
    /// of order or listed twice), as git writes trees. Only then do index entries written from
    /// this table make up that object, as the index's cache tree claims.
    canonical: bool,
}

/// Git's tree entry order: names compare bytewise, with a directory's name
/// followed by an implicit `/`.
fn tree_order(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> Ordering {
    let common = a.len().min(b.len());
    a[..common].cmp(&b[..common]).then_with(|| {
        let next = |name: &[u8], dir: bool| name.get(common).copied().or(dir.then_some(b'/'));
        next(a, a_dir).cmp(&next(b, b_dir))
    })
}

impl TreeTable {
    pub fn entries(&self) -> &[TEntry] {
        &self.entries
    }

    pub fn name(&self, e: &TEntry) -> &[u8] {
        &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    pub fn find(&self, name: &[u8]) -> Option<&TEntry> {
        // The caller doesn't know whether `name` is a directory; try both positions.
        [false, true].into_iter().find_map(|dir| {
            let i = self
                .entries
                .binary_search_by(|e| {
                    tree_order(self.name(e), e.kind == EntryKind::Tree, name, dir)
                })
                .ok()?;
            Some(&self.entries[i])
        })
    }
}

/// A directory of one snapshot. Subdirectories of a directory are contiguous:
/// the child for entry `e` is `first_child + e.ord`.
#[derive(Clone, Copy)]
pub struct DirRec {
    pub tree: u32,
    pub first_child: u32,
}

impl DirRec {
    /// Inode of entry `e` of this directory, in snapshot `slot`.
    pub fn child_ino(&self, slot: u32, e: &TEntry) -> u64 {
        if e.is_dir() {
            inode::dir(slot, self.first_child + e.ord)
        } else {
            inode::file(e.id)
        }
    }
}

/// Object ids are uniformly distributed, so their first bytes are a good hash.
fn file_hash(oid: &ObjectId, kind: EntryKind) -> u64 {
    let bytes: [u8; 8] = oid.as_bytes()[..8]
        .try_into()
        .expect("object ids are 20 bytes");
    u64::from_ne_bytes(bytes) ^ kind as u64
}

/// The store's tables and file records are append-only: reads take no lock, so
/// a lookup never waits behind a tree load, nor a load behind a long walk
/// (`write_index`, `dir_table`). Only the maps from object ids to ids are
/// locked, and pushes happen under their write lock.
struct Trees {
    tables: AppendVec<TreeTable>,
    ids: RwLock<gix::hashtable::HashMap<ObjectId, u32>>,
}

/// What one `load_tree` found missing.
#[derive(Default)]
struct Gaps {
    /// Set once anything is: until then, no lock is taken.
    any: std::sync::atomic::AtomicBool,
    objects: parking_lot::Mutex<std::collections::HashSet<ObjectId>>,
    /// Trees that aren't complete (missing, or with something missing below).
    trees: parking_lot::Mutex<std::collections::HashSet<ObjectId>>,
}

impl Gaps {
    fn add(&self, oid: ObjectId) {
        self.objects.lock().insert(oid);
        self.any.store(true, AtomicOrdering::Relaxed);
    }
}

#[derive(Default)]
struct Files {
    recs: AppendVec<FileRec>,
    /// Indices into `recs`, hashed and compared through `recs`, so each slot is
    /// only 4 bytes (keying by (ObjectId, EntryKind) cost ~35 MB for chromium).
    ids: RwLock<HashTable<u32>>,
}

impl Files {
    fn rec(&self, id: u32) -> &FileRec {
        &self.recs[id as usize]
    }

    fn find(
        &self,
        ids: &HashTable<u32>,
        hash: u64,
        oid: &ObjectId,
        kind: EntryKind,
    ) -> Option<u32> {
        ids.find(hash, |&id| {
            let f = self.rec(id);
            f.oid == *oid && f.kind == kind
        })
        .copied()
    }
}

pub struct Store {
    trees: Trees,
    files: Files,
}

pub struct Stats {
    pub trees: usize,
    pub entries: usize,
    pub files: usize,
}

impl Default for Store {
    fn default() -> Self {
        let oid = ObjectId::empty_tree(gix::hash::Kind::Sha1);
        let trees = Trees {
            tables: AppendVec::default(),
            // The real empty tree object is the same table; avoids storing it twice.
            ids: RwLock::new([(oid, EMPTY_TREE)].into_iter().collect()),
        };
        let empty = trees.tables.push(TreeTable {
            entries: Box::new([]),
            names: Box::new([]),
            oid,
            index_entries: 0,
            canonical: true,
        });
        debug_assert_eq!(empty as u32, EMPTY_TREE);
        Store {
            trees,
            files: Default::default(),
        }
    }
}

impl Store {
    pub fn tree(&self, id: u32) -> &TreeTable {
        &self.trees.tables[id as usize]
    }

    pub fn file(&self, id: u32) -> Option<FileRec> {
        self.files.recs.get(id as usize).copied()
    }

    pub fn stats(&self) -> Stats {
        // One view: the counts agree while loads push.
        let tables = self.trees.tables.view();
        Stats {
            trees: tables.len() - 1, // excluding the built-in empty table
            entries: tables.iter().map(|t| t.entries.len()).sum(),
            files: self.files.recs.len(),
        }
    }

    /// Returns the id of a tree, decoding it (and, in parallel, any subtrees not
    /// seen before) on first use; on a partial clone, fetching what is missing
    /// (`promisor::load_tree`).
    pub fn load_tree(&self, oid: ObjectId) -> Result<u32> {
        promisor::load_tree(self, oid)
    }

    /// `load_tree` without fetching: if objects are missing, fails with
    /// `git::Missing` listing all of them, so one fetch can bring them; a tree
    /// that isn't complete is never stored.
    pub fn load_tree_local(&self, oid: ObjectId) -> Result<u32> {
        if let Some(&id) = self.trees.ids.read().get(&oid) {
            return Ok(id);
        }
        // Once per load, not once per missing object (see `with_repo_no_refresh`).
        git::refresh_packs();
        let gaps = Gaps::default();
        match self.walk_tree(oid, &gaps)? {
            Some(id) => Ok(id),
            None => {
                let missing = gaps.objects.into_inner().into_iter().collect();
                Err(git::Missing(missing).into())
            }
        }
    }

    /// `load_tree` of `oid`, `None` if it isn't complete: the missing objects
    /// are then recorded in `gaps`, and the incomplete trees too, so a subtree
    /// that appears at many paths is walked once.
    fn walk_tree(&self, oid: ObjectId, gaps: &Gaps) -> Result<Option<u32>> {
        if let Some(&id) = self.trees.ids.read().get(&oid) {
            return Ok(Some(id));
        }
        if gaps.any.load(AtomicOrdering::Relaxed) && gaps.trees.lock().contains(&oid) {
            return Ok(None);
        }
        let Some(git::Tree {
            entries: mut raw,
            names,
        }) = git::tree_entries(oid)?
        else {
            gaps.add(oid);
            gaps.trees.lock().insert(oid);
            return Ok(None);
        };
        let order = |a: &git::Entry, b: &git::Entry| {
            tree_order(
                &names[a.name.clone()],
                a.kind == EntryKind::Tree,
                &names[b.name.clone()],
                b.kind == EntryKind::Tree,
            )
        };
        let canonical = raw
            .windows(2)
            .all(|w| order(&w[0], &w[1]) == Ordering::Less);
        // Git already stores trees in this order; sorting keeps malformed trees searchable.
        raw.sort_unstable_by(order);
        // Every child is tried, so all that is missing is known at once.
        let ids: Vec<Option<u32>> = raw
            .par_iter()
            .map(|e| match e.kind {
                EntryKind::Tree => self.walk_tree(e.oid, gaps),
                kind => {
                    let id = self.file_id(e.oid, kind)?;
                    if id.is_none() {
                        gaps.add(e.oid);
                    }
                    Ok(id)
                }
            })
            .collect::<Result<_>>()?;
        let Some(ids) = ids.into_iter().collect::<Option<Vec<u32>>>() else {
            gaps.trees.lock().insert(oid);
            return Ok(None);
        };

        // Names stay where the tree object had them; entries point into them.
        let mut entries = Vec::with_capacity(raw.len());
        let mut ord = 0;
        for (e, id) in raw.iter().zip(ids) {
            let entry = TEntry {
                name_off: e.name.start as u32,
                name_len: e.name.len() as u16,
                kind: e.kind,
                id,
                ord,
            };
            if entry.is_dir() {
                ord += 1;
            }
            entries.push(entry);
        }
        let index_entries = entries
            .iter()
            .map(|e| match e.kind {
                EntryKind::Tree => self.tree(e.id).index_entries,
                _ => 1,
            })
            .sum();
        let table = TreeTable {
            entries: entries.into(),
            names: names.into(),
            oid,
            index_entries,
            canonical,
        };

        let mut ids = self.trees.ids.write();
        if let Some(&id) = ids.get(&oid) {
            return Ok(Some(id)); // decoded concurrently by another thread
        }
        let id = self.trees.tables.push(table) as u32;
        ids.insert(oid, id);
        Ok(Some(id))
    }

    /// The file id of blob (or submodule commit) `oid`; `None` if the blob
    /// isn't in the object database.
    fn file_id(&self, oid: ObjectId, kind: EntryKind) -> Result<Option<u32>> {
        let hash = file_hash(&oid, kind);
        if let Some(id) = self.files.find(&self.files.ids.read(), hash, &oid, kind) {
            return Ok(Some(id));
        }
        // Gitlink commits usually are not in this repository's object database.
        let size = if kind == EntryKind::Commit {
            0
        } else {
            let Some(size) = git::object_size(oid)? else {
                return Ok(None);
            };
            size
        };
        let mut ids = self.files.ids.write();
        if let Some(id) = self.files.find(&ids, hash, &oid, kind) {
            return Ok(Some(id)); // added concurrently by another thread
        }
        let id = self.files.recs.push(FileRec { oid, size, kind }) as u32;
        // A growing table rehashes every id, under the lock: without atomics.
        let recs = self.files.recs.view();
        ids.insert_unique(hash, id, |&id| {
            let f = &recs[id as usize];
            file_hash(&f.oid, f.kind)
        });
        Ok(Some(id))
    }

    /// Lays out the directories of a snapshot rooted at `root` (breadth first).
    pub fn dir_table(&self, root: u32) -> Box<[DirRec]> {
        let tables = self.trees.tables.view();
        let mut dirs = vec![DirRec {
            tree: root,
            first_child: 0,
        }];
        let mut i = 0;
        while i < dirs.len() {
            dirs[i].first_child = dirs.len() as u32;
            for e in tables[dirs[i].tree as usize].entries() {
                if e.is_dir() {
                    // Submodules are shown as empty directories.
                    let tree = if e.kind == EntryKind::Tree {
                        e.id
                    } else {
                        EMPTY_TREE
                    };
                    dirs.push(DirRec {
                        tree,
                        first_child: 0,
                    });
                }
            }
            i += 1;
        }
        dirs.into()
    }

    /// Writes the git index entries of a tree, in index order (tables are in tree
    /// order, so a depth-first walk yields it), and its cache tree (the `TREE`
    /// extension: entry count and tree id of every directory, which lets `git
    /// status` skip comparing unchanged directories with HEAD entry by entry).
    /// `ino(path, dir, entry)` gives the low 32 bits of the inode `stat` reports
    /// for each entry.
    pub fn write_index(
        &self,
        dirs: &[DirRec],
        w: &mut IndexWriter,
        ino: impl Fn(&[u8], &DirRec, &TEntry) -> u32,
    ) {
        let walk = IndexWalk {
            tables: self.trees.tables.view(),
            files: self.files.recs.view(),
            dirs,
            ino,
        };
        walk.dir(0, b"", &mut Vec::new(), w);
    }
}

struct IndexWalk<'a, F> {
    tables: View<'a, TreeTable>,
    files: View<'a, FileRec>,
    dirs: &'a [DirRec],
    ino: F,
}

impl<F: Fn(&[u8], &DirRec, &TEntry) -> u32> IndexWalk<'_, F> {
    fn dir(&self, dir: u32, name: &[u8], path: &mut Vec<u8>, w: &mut IndexWriter) {
        let rec = self.dirs[dir as usize];
        let table = &self.tables[rec.tree as usize];
        // A cache tree node comes before its subdirectories' (empty ones
        // included, with 0 entries, as git's own `read-tree` writes them).
        let subtrees = table
            .entries()
            .iter()
            .filter(|e| e.kind == EntryKind::Tree)
            .count();
        let valid = table.canonical.then_some((table.index_entries, &table.oid));
        w.push_tree(name, valid, subtrees as u32);
        for e in table.entries() {
            let len = path.len();
            path.extend_from_slice(table.name(e));
            if e.kind == EntryKind::Tree {
                path.push(b'/');
                self.dir(rec.first_child + e.ord, table.name(e), path, w);
            } else {
                // Submodules are index entries but empty directories in the mount.
                let f = &self.files[e.id as usize];
                w.push(path, e.kind, &f.oid, f.size, (self.ino)(path, &rec, e));
            }
            path.truncate(len);
        }
    }
}

/// What is at a path of a stored tree.
#[derive(Clone, Copy)]
pub enum Lower {
    Tree(u32),
    /// Submodule: an empty directory.
    Gitlink,
    File(u32),
}

impl Lower {
    pub fn of(e: &TEntry) -> Lower {
        match e.kind {
            EntryKind::Tree => Lower::Tree(e.id),
            EntryKind::Commit => Lower::Gitlink,
            _ => Lower::File(e.id),
        }
    }
}

impl Store {
    /// The entry at `path` (`/`-separated) below tree `tree`, if any.
    pub fn entry_at(&self, tree: u32, path: &[u8]) -> Option<Lower> {
        if path.is_empty() {
            return Some(Lower::Tree(tree));
        }
        self.tree_entry_at(tree, path).as_ref().map(Lower::of)
    }

    /// The tree entry at `path` (`/`-separated, not empty) below tree `tree`,
    /// if any.
    pub fn tree_entry_at(&self, tree: u32, path: &[u8]) -> Option<TEntry> {
        let mut at = tree;
        let mut parts = path.split(|b| *b == b'/').peekable();
        loop {
            let e = *self.tree(at).find(parts.next()?)?;
            if parts.peek().is_none() {
                return Some(e);
            }
            if e.kind != EntryKind::Tree {
                return None;
            }
            at = e.id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_repo::{commit, tip};

    /// A commit on `parent` with `files` (path, content) added.
    fn commit_with(parent: Option<&str>, files: impl Iterator<Item = (String, String)>) -> String {
        let files: Vec<(String, String)> = files.collect();
        let files: Vec<(&str, Option<&str>)> = (files.iter())
            .map(|(p, c)| (p.as_str(), Some(c.as_str())))
            .collect();
        commit(parent, &files)
    }

    /// Trees load on several threads at once, each shared subtree stored
    /// once, while readers walk what is stored: reads take no lock, so they
    /// must only ever see complete tables. Whether reads overlap the pushes
    /// is up to the scheduler (`append::tests` races reads with pushes alone).
    #[test]
    fn loads_and_reads_race() {
        let shared = (0..40).map(|i| (format!("store-race/shared/{i}"), format!("s{i}")));
        let base = commit_with(None, shared);
        let roots: Vec<ObjectId> = (0..16)
            .map(|n| {
                let own = (0..20).map(|i| {
                    (
                        format!("store-race/own{n}/d{}/{i}", i % 4),
                        format!("{n}.{i}"),
                    )
                });
                tip(&commit_with(Some(&base), own)).tree
            })
            .collect();

        let store = &Store::default();
        let done = &std::sync::atomic::AtomicBool::new(false);
        let ids = std::thread::scope(|s| {
            for _ in 0..2 {
                crate::spawn::scoped(s, "reader", move || {
                    while !done.load(AtomicOrdering::Relaxed) {
                        let n = store.trees.tables.len();
                        for id in 0..n as u32 {
                            for e in store.tree(id).entries() {
                                match e.kind {
                                    EntryKind::Tree => assert!(store.tree(e.id).index_entries > 0),
                                    _ => assert!(store.file(e.id).is_some()),
                                }
                            }
                        }
                    }
                })
                .unwrap();
            }
            let loads: Vec<_> = (roots.iter().chain(&roots))
                .map(|&root| {
                    crate::spawn::scoped(s, "load", move || store.load_tree_local(root).unwrap())
                        .unwrap()
                })
                .collect();
            // The readers stop before any failure is raised: else the scope
            // would wait on them forever.
            let joined: Vec<_> = loads.into_iter().map(|l| l.join()).collect();
            done.store(true, AtomicOrdering::Relaxed);
            joined
        });
        let ids: Vec<u32> = ids.into_iter().map(|id| id.unwrap()).collect();
        // Each root loaded twice, concurrently: one id each time.
        assert_eq!(ids[..16], ids[16..]);
        // The shared subtree is stored once, under its object id.
        let shared_dirs: Vec<u32> = ids[..16]
            .iter()
            .map(|&root| match store.entry_at(root, b"store-race/shared") {
                Some(Lower::Tree(id)) => id,
                _ => panic!("no shared tree"),
            })
            .collect();
        assert!(shared_dirs.iter().all(|&id| id == shared_dirs[0]));
        for (id, table) in store.trees.tables.view().iter().enumerate() {
            assert_eq!(store.trees.ids.read().get(&table.oid), Some(&(id as u32)));
        }
    }
}
