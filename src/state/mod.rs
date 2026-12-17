//! A workspace's stored state, mounted or not: where it is, what is in it, and
//! what commands do with it without going through the mount.
//!
//! - `agents`: the agents in it (presence), and what following told them.
//! - `markers`, `reads`: the formats of its deletion log and read log.
//! - `status`: its uncommitted changes, ignored files, last change, line counts.
//! - `retire`: the rules for removing a workspace or a snapshot's
//!   registration.
//! - `fork`: a new branch with a copy of a workspace (`branch --with-changes`).
//! - `task`: the task folder (the `.task` link), kept apart from the changes.
//!
//! The state of the workspace of branch `b` is `.git/gitfold/<id>/`, `<id>`
//! being `b` with `%`, `/` and a leading `.` escaped (`workspace_id`): `base` (the
//! commit its changes are against, written last when it is made, so its
//! presence means the workspace was opened), `branch`, `upper/`, `markers`,
//! `times`, `reads`, `tmp/`. Its worktree registration (the admin directory,
//! with its index and HEAD) is `.git/worktrees/gitfold-ws-<id>/`.

pub mod agents;
pub mod fork;
pub mod markers;
pub mod reads;
pub mod retire;
pub mod status;
pub mod task;

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gix::ObjectId;
use gix::objs::tree::EntryKind;

use crate::fsutil::write_atomic;
use crate::git::{self, worktree};
use crate::store::FileRec;

/// The file naming a workspace's base commit.
pub const BASE: &str = "base";
/// The file naming its branch (for people: the id is escaped).
const BRANCH: &str = "branch";
/// The directory of the files that differ from the base.
pub const UPPER: &str = "upper";
/// The log of deleted paths (whiteouts, opaque directories).
pub const MARKERS: &str = "markers";
/// The timestamps of files dropped from upper.
pub const TIMES: &str = "times";
/// Upper files to drop once checked identical to the base: paths, each
/// followed by NUL (see `rebase`).
pub const DROPS: &str = "drops";
/// Copy-ups in progress.
const TMP: &str = "tmp";
/// The read log (`reads`): what Claude Code's hook reported.
pub const READS: &str = "reads";
/// A workspace's worktree registration is `<common>/worktrees/<prefix><id>`.
pub const ADMIN_PREFIX: &str = "gitfold-ws-";

/// Where the stored state of one workspace is.
#[derive(Clone)]
pub struct StateDir {
    /// The repository's git common directory.
    pub common_dir: PathBuf,
    /// The workspace's branch.
    pub branch: String,
    /// The branch, escaped (`workspace_id`).
    pub id: String,
    /// `.git/gitfold/<id>`.
    pub dir: PathBuf,
    /// Its worktree registration, `.git/worktrees/gitfold-ws-<id>`.
    pub admin: PathBuf,
}

impl StateDir {
    /// The state of the workspace of `branch` in repository `common_dir`.
    pub fn of(common_dir: &Path, branch: &str) -> StateDir {
        StateDir::of_id(common_dir, &workspace_id(branch), branch)
    }

    /// The state of the workspace with id `id`, of `branch`.
    fn of_id(common_dir: &Path, id: &str, branch: &str) -> StateDir {
        StateDir {
            common_dir: common_dir.to_path_buf(),
            branch: branch.to_string(),
            id: id.to_string(),
            dir: state_root(common_dir).join(id),
            admin: common_dir
                .join("worktrees")
                .join(format!("{ADMIN_PREFIX}{id}")),
        }
    }

    /// Whether the workspace was opened (it has a base).
    pub fn opened(&self) -> bool {
        self.dir.join(BASE).exists()
    }

    /// Its base commit.
    pub fn read_base(&self) -> Result<git::Commit> {
        read_base(&self.dir)
    }

    pub fn upper(&self) -> PathBuf {
        self.dir.join(UPPER)
    }

    pub fn markers(&self) -> PathBuf {
        self.dir.join(MARKERS)
    }

    pub fn times(&self) -> PathBuf {
        self.dir.join(TIMES)
    }

    pub fn drops(&self) -> PathBuf {
        self.dir.join(DROPS)
    }

    pub fn tmp(&self) -> PathBuf {
        self.dir.join(TMP)
    }

    pub fn reads(&self) -> PathBuf {
        self.dir.join(READS)
    }

    /// Records `base` as its base, atomically.
    pub fn write_base(&self, base: &ObjectId) -> io::Result<()> {
        write_base(&self.dir, base)
    }

    /// The ref keeping its base from `git gc`.
    pub fn pin_ref(&self) -> String {
        worktree::pin_ref(&self.id)
    }

    /// Points its pin ref at `base`.
    pub fn pin(&self, base: &ObjectId) -> Result<()> {
        worktree::pin(&self.common_dir, &self.pin_ref(), base)
    }

    /// The git operation under way (or stopped half-way) in its worktree, if
    /// any (see `worktree::git_busy`).
    pub fn git_busy(&self) -> Option<worktree::GitBusy> {
        worktree::git_busy(&self.common_dir, &self.admin, &self.branch)
    }

    /// Its registration's git index.
    pub fn index(&self) -> PathBuf {
        self.admin.join("index")
    }
}

/// `<common>/gitfold`: the workspaces' state directories, by id.
pub fn state_root(common_dir: &Path) -> PathBuf {
    common_dir.join("gitfold")
}

/// A workspace's id, naming its state and registration directories: the branch
/// with `%` and `/` escaped, and a leading `.`, so no id is `.` or `..` (or
/// the dot names kept next to the ids), whatever the name: git refuses such
/// branch names, but one not checked would point a removal elsewhere.
pub fn workspace_id(branch: &str) -> String {
    let id = branch.replace('%', "%25").replace('/', "%2F");
    match id.strip_prefix('.') {
        Some(rest) => format!("%2E{rest}"),
        None => id,
    }
}

/// The branch of workspace id `id` (inverse of `workspace_id`).
pub fn workspace_branch(id: &str) -> String {
    let id = match id.strip_prefix("%2E") {
        Some(rest) => format!(".{rest}"),
        None => id.to_string(),
    };
    id.replace("%2F", "/").replace("%25", "%")
}

/// The directory holding `path` (the root: empty), for paths below a
/// workspace's root.
pub fn parent(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|b| *b == b'/').unwrap_or(0)]
}

/// The last component of `path` (below a workspace's root).
pub fn name(path: &[u8]) -> &[u8] {
    &path[path.iter().rposition(|b| *b == b'/').map_or(0, |i| i + 1)..]
}

/// `dir/name`, for paths below a workspace's root (`dir` empty: the root).
pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = dir.to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// Where `path` (below a workspace's root) is in its upper directory `upper`.
pub fn upper_path(upper: &Path, path: &[u8]) -> PathBuf {
    match path.is_empty() {
        true => upper.to_path_buf(),
        false => upper.join(std::ffi::OsStr::from_bytes(path)),
    }
}

/// Paths, and the directories above them: what meets them (`touches`), as
/// two changes meet in a merge.
#[derive(Default)]
pub struct PathTree {
    paths: std::collections::HashSet<Vec<u8>>,
    /// Every directory above a path.
    dirs: std::collections::HashSet<Vec<u8>>,
}

impl PathTree {
    pub fn new(paths: impl IntoIterator<Item = Vec<u8>>) -> PathTree {
        let paths: std::collections::HashSet<Vec<u8>> = paths.into_iter().collect();
        let dirs = (paths.iter())
            .flat_map(|p| ancestors(p))
            .map(<[u8]>::to_vec)
            .collect();
        PathTree { paths, dirs }
    }

    /// Whether `path` is one of them, a directory above one, or (one being a
    /// file where `path` is a directory) below one.
    pub fn touches(&self, path: &[u8]) -> bool {
        self.paths.contains(path)
            || self.dirs.contains(path)
            || ancestors(path).any(|d| self.paths.contains(d))
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.paths.iter().map(Vec::as_slice)
    }
}

/// The path prefixes of `path` at `/` boundaries, shortest first, excluding
/// `path`.
pub fn ancestors(path: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| &path[..i])
}

/// A stored workspace: its branch and where its state is.
pub struct Stored {
    pub branch: String,
    pub state: StateDir,
}

/// The workspaces stored in repository `common_dir`, by branch.
pub fn list(common_dir: &Path) -> Result<Vec<Stored>> {
    let dir = state_root(common_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    let mut list = Vec::new();
    for entry in entries {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        // Not a workspace: `.tasks`, `.control`, the fallback `.lock`
        // (`lock::lock`; branch names, so ids, never start with a dot).
        if id.starts_with('.') {
            continue;
        }
        let branch = read_branch(&entry.path()).unwrap_or_else(|| workspace_branch(&id));
        list.push(Stored {
            state: StateDir::of_id(common_dir, &id, &branch),
            branch,
        });
    }
    list.sort_by(|a, b| a.branch.cmp(&b.branch));
    Ok(list)
}

/// The base commit of the workspace stored in `dir`.
fn read_base(dir: &Path) -> Result<git::Commit> {
    let base_file = dir.join(BASE);
    let hex = fs::read_to_string(&base_file)
        .with_context(|| format!("reading {}", base_file.display()))?;
    git::resolve(hex.trim())
}

/// Records `base` as the base of the workspace stored in `dir`, atomically.
pub fn write_base(dir: &Path, base: &ObjectId) -> io::Result<()> {
    write_atomic(&dir.join(BASE), format!("{base}\n").as_bytes())
}

/// Records `branch` as the branch of the workspace stored in `dir`.
pub fn write_branch(dir: &Path, branch: &str) -> io::Result<()> {
    write_atomic(&dir.join(BRANCH), format!("{branch}\n").as_bytes())
}

/// The branch recorded for the workspace stored in `dir`, if readable.
fn read_branch(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(BRANCH)).ok()?;
    Some(text.trim_end_matches('\n').to_string())
}

/// How `matches_stored` compares modes.
#[derive(Clone, Copy)]
pub enum ModeCheck {
    /// All permission bits, as shown in the mount (an invisible rebase needs it).
    Exact,
    /// Only the executable bit, as git records it.
    Git,
}

/// Whether the file at `path` (with metadata `meta`) has the content and mode
/// of stored file `rec`.
pub fn matches_stored(
    path: &Path,
    meta: &fs::Metadata,
    rec: &FileRec,
    modes: ModeCheck,
) -> io::Result<bool> {
    let data = if rec.kind == EntryKind::Link {
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        fs::read_link(path)?.as_os_str().as_bytes().to_vec()
    } else {
        let same_mode = match modes {
            ModeCheck::Exact => meta.mode() & 0o7777 == rec.perm().into(),
            ModeCheck::Git => (meta.mode() & 0o100 != 0) == (rec.kind == EntryKind::BlobExecutable),
        };
        if !meta.is_file() || meta.len() != rec.size || !same_mode {
            return Ok(false);
        }
        fs::read(path)?
    };
    let oid = gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, &data)
        .map_err(io::Error::other)?;
    Ok(oid == rec.oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_meet_through_directories_both_ways() {
        let t = PathTree::new(["a/b/c.txt", "d"].map(|p| p.as_bytes().to_vec()));
        assert!(t.touches(b"a/b/c.txt"), "the same path");
        assert!(
            t.touches(b"a/b"),
            "a directory above one (replaced by a file)"
        );
        assert!(
            t.touches(b"d/x"),
            "below one (a file replaced by a directory)"
        );
        assert!(!t.touches(b"a/bc"), "a sibling with a common prefix");
        assert!(!t.touches(b"dx"));
    }

    /// Ids name directories: no `/`, and the branch reads back from its id.
    #[test]
    fn workspace_ids_round_trip() {
        for branch in [
            "main",
            "agent/task-17",
            "a%2Fb",
            "100%",
            "x/%25/y",
            "..",
            ".",
            ".x",
            "%2Ex",
        ] {
            let id = workspace_id(branch);
            assert!(!id.contains('/') && !id.starts_with('.'), "{id}");
            assert_eq!(workspace_branch(&id), branch);
        }
        assert_eq!(workspace_id("agent/task-17"), "agent%2Ftask-17");
    }

    /// Paths below a workspace's root: its ancestors, nearest last, and where
    /// it is in upper (the root itself included).
    #[test]
    fn workspace_paths() {
        let got: Vec<&[u8]> = ancestors(b"a/b/c").collect();
        assert_eq!(got, [&b"a"[..], b"a/b"]);
        assert_eq!(ancestors(b"top").count(), 0);
        assert_eq!(join(b"", b"x"), b"x");
        assert_eq!(join(b"a/b", b"x"), b"a/b/x");
        let upper = Path::new("/s/upper");
        assert_eq!(upper_path(upper, b""), upper);
        assert_eq!(upper_path(upper, b"a/b"), Path::new("/s/upper/a/b"));
    }

    /// The base and branch files read back as written.
    #[test]
    fn base_and_branch_round_trip() {
        let dir = std::env::temp_dir().join(format!("gitfold-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let id = ObjectId::from_hex(b"0123456789abcdef0123456789abcdef01234567").unwrap();
        write_base(&dir, &id).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(BASE)).unwrap(),
            format!("{id}\n")
        );
        write_branch(&dir, "agent/x").unwrap();
        assert_eq!(read_branch(&dir).as_deref(), Some("agent/x"));
        fs::remove_dir_all(dir).unwrap();
    }
}
