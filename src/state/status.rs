//! What a workspace changes relative to its base, read from its state
//! directory without mounting (for `gitfold list` and `gitfold remove`).
//!
//! A changed path is an upper file or symlink whose content or executable bit
//! differs from the base's file at that path (or that the base doesn't have).
//! A deleted path is a base file or submodule the view no longer shows: hidden
//! by a whiteout or an opaque directory, or below a path upper replaced with a
//! file, and not present in upper as a file. Directories alone are not changes,
//! as for git.
//!
//! Untracked upper files git ignores (by the `.gitignore` files the workspace
//! shows, `info/exclude` or `core.excludesFile`) are counted apart: not changes,
//! as for `git worktree remove`. As for git, an untracked directory holding a
//! repository (`.git`) is one entry, and nothing under a submodule counts as
//! ignored.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use gix::ObjectId;
use gix::objs::tree::EntryKind;

use super::markers::{Markers, PathSet, hidden};
use super::{ModeCheck, StateDir, matches_stored};
use super::{ancestors, join, upper_path};
use crate::fsutil::not_found;
use crate::git;
use crate::store::{Lower, Store, TreeTable};

pub struct Status {
    pub base: ObjectId,
    pub changed: Vec<Vec<u8>>,
    pub deleted: Vec<Vec<u8>>,
    /// How many untracked upper files git ignores (build output): not
    /// changes, as for `git worktree remove`.
    pub ignored: usize,
    /// The newest modification time in upper (files, directories), if any:
    /// when something was last written, created or removed there.
    pub newest: Option<SystemTime>,
    /// The base's root tree in the store.
    tree: u32,
}

/// What happened to a path, as `git diff --name-status` says it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

impl Change {
    pub fn letter(self) -> char {
        match self {
            Change::Added => 'A',
            Change::Modified => 'M',
            Change::Deleted => 'D',
        }
    }
}

/// Lines added and removed at a path, as `git diff --numstat` counts them, or
/// `None` for a binary file (a NUL in its first 8000 bytes, as git decides).
pub type LineCounts = Option<(u32, u32)>;

impl Status {
    /// The lines `change` at `path` added and removed relative to the base,
    /// with upper in `state`: the base's blob against upper's file (a
    /// symlink's target, as git diffs it).
    pub fn line_counts(
        &self,
        store: &Store,
        state: &StateDir,
        change: Change,
        path: &[u8],
    ) -> Result<LineCounts> {
        let before = match store.entry_at(self.tree, path) {
            Some(Lower::File(id)) if change != Change::Added => {
                let rec = store.file(id).context("stored file")?;
                git::read_blob(rec.oid)?
            }
            // A submodule: one line, its commit, as git shows it.
            Some(Lower::Gitlink) => b"Subproject commit\n".to_vec(),
            _ => Vec::new(),
        };
        let upper = upper_path(&state.upper(), path);
        let after = match change {
            Change::Deleted => Vec::new(),
            _ => {
                let meta = fs::symlink_metadata(&upper)?;
                if meta.is_symlink() {
                    fs::read_link(&upper)?.into_os_string().into_vec()
                } else if meta.is_dir() {
                    // An untracked repository: git shows it as one entry.
                    return Ok(None);
                } else {
                    fs::read(&upper)?
                }
            }
        };
        let binary = |d: &[u8]| d[..d.len().min(8000)].contains(&0);
        if binary(&before) || binary(&after) {
            return Ok(None);
        }
        let input = imara_diff::InternedInput::new(
            imara_diff::sources::byte_lines(&before),
            imara_diff::sources::byte_lines(&after),
        );
        let diff = imara_diff::Diff::compute(imara_diff::Algorithm::Myers, &input);
        Ok(Some((diff.count_additions(), diff.count_removals())))
    }

    /// Every changed and deleted path, sorted, with what happened to it:
    /// modified if the base has a file (or submodule) there, else added (a file
    /// where the base has a directory is added; the directory's files are
    /// deleted).
    pub fn changes(&self, store: &Store) -> Vec<(Change, &[u8])> {
        let mut all: Vec<(Change, &[u8])> = self
            .changed
            .iter()
            .map(|p| match store.entry_at(self.tree, p) {
                Some(Lower::File(_) | Lower::Gitlink) => (Change::Modified, p.as_slice()),
                _ => (Change::Added, p.as_slice()),
            })
            .chain(self.deleted.iter().map(|p| (Change::Deleted, p.as_slice())))
            .collect();
        all.sort_by(|a, b| a.1.cmp(b.1));
        all
    }
}

impl StateDir {
    /// Whether the workspace may have uncommitted changes on one of `paths`,
    /// as stored: an upper entry at one, a file above one, or a marker
    /// hiding one. More than `status` would say (an upper file may match the
    /// base again), and much cheaper: a check before asking git.
    pub fn may_change<'a>(&self, paths: impl IntoIterator<Item = &'a [u8]>) -> Result<bool> {
        let upper = self.upper();
        let (whiteouts, opaque) = Markers::read(&self.markers())?;
        let meta = |p: &[u8]| fs::symlink_metadata(upper_path(&upper, p)).ok();
        // Directories above the paths, each looked at once: whether upper
        // has a file there.
        let mut file_above: HashMap<&[u8], bool> = HashMap::new();
        for path in paths {
            if hidden(&whiteouts, &opaque, path) || meta(path).is_some() {
                return Ok(true);
            }
            for dir in ancestors(path) {
                let file = *(file_above.entry(dir))
                    .or_insert_with(|| meta(dir).is_some_and(|m| !m.is_dir()));
                if file {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// The changes of the workspace stored in `state`.
pub fn status(store: &Store, state: &StateDir) -> Result<Status> {
    status_with(store, state, true)
}

/// `status`, its base's tree fetched if missing (a partial clone) when
/// `fetch`, else failing (`git::Missing`).
fn status_with(store: &Store, state: &StateDir, fetch: bool) -> Result<Status> {
    let common_dir = &state.common_dir;
    let base = state.read_base()?;
    let tree = match fetch {
        true => store.load_tree(base.tree)?,
        false => store.load_tree_local(base.tree)?,
    };
    let (whiteouts, opaque) = Markers::read(&state.markers())?;
    let upper = state.upper();
    let mut buf = Vec::new();
    // The worktree's own view of the config (worktree config, `includeIf`).
    let config_dir = match state.admin.exists() {
        true => &state.admin,
        false => common_dir,
    };
    let ignore = gix::ignore::Search::from_git_dir(
        common_dir,
        git::excludes_file(config_dir)?,
        &mut buf,
        Default::default(),
    )?;
    let mut walk = Walk {
        store,
        upper: &upper,
        whiteouts: &whiteouts,
        opaque: &opaque,
        ignore,
        changed: Vec::new(),
        deleted: BTreeSet::new(),
        ignored: 0,
        newest: None,
    };
    walk.changed_below(b"", Some(tree), Ignoring::Match)?;
    let Walk {
        changed,
        mut deleted,
        ignored,
        newest,
        ..
    } = walk;
    // Base entries hidden by a marker (one below another marked path is
    // covered by the walk of the outer one).
    let marked = |p: &[u8]| whiteouts.contains(p) || opaque.contains(p);
    for path in whiteouts.iter().chain(&opaque) {
        if !ancestors(path).any(marked)
            && let Some(lower) = store.entry_at(tree, path)
        {
            deleted_below(store, &upper, path, lower, &mut deleted)?;
        }
    }
    Ok(Status {
        base: base.id,
        changed,
        deleted: deleted.into_iter().collect(),
        ignored,
        newest,
        tree,
    })
}

/// The walk of upper behind `status`.
struct Walk<'a> {
    store: &'a Store,
    upper: &'a Path,
    whiteouts: &'a PathSet,
    opaque: &'a PathSet,
    /// Ignore patterns: global and `info/exclude`, then the `.gitignore` of
    /// each directory from the root down to the one being walked.
    ignore: gix::ignore::Search,
    changed: Vec<Vec<u8>>,
    deleted: BTreeSet<Vec<u8>>,
    ignored: usize,
    newest: Option<SystemTime>,
}

/// Which untracked files below a directory count as ignored.
#[derive(Clone, Copy, PartialEq)]
enum Ignoring {
    /// Those the ignore patterns match.
    Match,
    /// All: git ignores the directory (patterns below can't re-include).
    All,
    /// None: the directory is a submodule's.
    Never,
}

impl Walk<'_> {
    /// Upper files and symlinks below `dir` (whose base tree is `tree`, if any)
    /// that differ from the base's, and base files below upper files that
    /// replaced a base directory, counting ignored untracked files as `ignoring`
    /// says.
    fn changed_below(&mut self, dir: &[u8], tree: Option<u32>, ignoring: Ignoring) -> Result<()> {
        let dir_path = upper_path(self.upper, dir);
        let entries = match fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(e) if not_found(&e) => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("listing {}", dir_path.display())),
        };
        // Directories below were seen as entries of their parent.
        if dir.is_empty() {
            self.saw(&fs::metadata(&dir_path)?);
        }
        let table = tree.map(|t| self.store.tree(t));
        let lists = self.ignore.patterns.len();
        if ignoring == Ignoring::Match {
            self.add_gitignore(dir, table)?;
        }
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let path = join(dir, name.as_bytes());
            let lower = table
                .as_ref()
                .and_then(|t| t.find(name.as_bytes()))
                .map(Lower::of);
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                // Gone since listed: the mount drops from upper what the
                // base holds (a file identical to it, a directory left empty).
                Err(e) if not_found(&e) => continue,
                Err(e) => return Err(e.into()),
            };
            self.saw(&meta);
            if meta.is_dir() {
                let below = match lower {
                    Some(Lower::Tree(t)) => Some(t),
                    _ => None,
                };
                // Git never looks inside an untracked directory holding a
                // repository: unless ignored, it is one untracked entry.
                if !matches!(lower, Some(Lower::Tree(_) | Lower::Gitlink))
                    && fs::symlink_metadata(entry.path().join(".git")).is_ok()
                {
                    if self.counts_ignored(ignoring, &path, true) {
                        self.ignored += 1;
                    } else {
                        self.changed.push(path);
                    }
                    continue;
                }
                let below_ignoring = match (ignoring, lower) {
                    // A submodule's files are its own; none counts as ignored.
                    (_, Some(Lower::Gitlink)) | (Ignoring::Never, _) => Ignoring::Never,
                    (Ignoring::All, _) => Ignoring::All,
                    (Ignoring::Match, _) if self.is_ignored(&path, true) => Ignoring::All,
                    (Ignoring::Match, _) => Ignoring::Match,
                };
                self.changed_below(&path, below, below_ignoring)?;
                continue;
            }
            let same = match lower {
                Some(Lower::File(id)) => {
                    let rec = self.store.file(id).context("stored file")?;
                    match matches_stored(&entry.path(), &meta, &rec, ModeCheck::Git) {
                        Ok(same) => same,
                        // Dropped while read: identical to the base's.
                        Err(e) if not_found(&e) => true,
                        Err(e) => return Err(e.into()),
                    }
                }
                // A file where the base has a directory: its files are gone.
                Some(dir @ (Lower::Tree(_) | Lower::Gitlink)) => {
                    deleted_below(self.store, self.upper, &path, dir, &mut self.deleted)?;
                    false
                }
                // Untracked: ignored output, or a new file.
                None if self.counts_ignored(ignoring, &path, false) => {
                    self.ignored += 1;
                    continue;
                }
                None => false,
            };
            if !same {
                self.changed.push(path);
            }
        }
        self.ignore.patterns.truncate(lists);
        Ok(())
    }

    /// Adds the patterns of `dir/.gitignore` as the workspace shows it: the
    /// upper entry if there is one, else the base's unless deleted (`table`: the
    /// base tree of `dir`). As for git, only a regular file counts: a symlink
    /// (git doesn't follow it), a directory or anything else gives no patterns.
    fn add_gitignore(&mut self, dir: &[u8], table: Option<&TreeTable>) -> Result<()> {
        let path = join(dir, b".gitignore");
        let upper = upper_path(self.upper, &path);
        let meta = match fs::symlink_metadata(&upper) {
            Ok(meta) => Some(meta),
            Err(e) if not_found(&e) => None,
            Err(e) => return Err(e.into()),
        };
        // Dropped between the two (identical to the base's): the base's.
        let read = match meta {
            Some(meta) if meta.is_file() => match fs::read(&upper) {
                Ok(bytes) => Some(Some(bytes)),
                Err(e) if not_found(&e) => None,
                Err(e) => return Err(e.into()),
            },
            Some(_) => Some(None),
            None => None,
        };
        let bytes = match read {
            Some(bytes) => bytes,
            None => match table.and_then(|t| t.find(b".gitignore")) {
                Some(e)
                    if matches!(e.kind, EntryKind::Blob | EntryKind::BlobExecutable)
                        && !hidden(self.whiteouts, self.opaque, &path) =>
                {
                    let rec = self.store.file(e.id).context("stored file")?;
                    Some(git::read_blob(rec.oid)?)
                }
                _ => None,
            },
        };
        if let Some(bytes) = bytes {
            let source = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&path));
            self.ignore.add_patterns_buffer(
                &bytes,
                source,
                Some(Path::new("")),
                Default::default(),
            )?;
        }
        Ok(())
    }

    /// Keeps the newest modification time seen.
    fn saw(&mut self, meta: &fs::Metadata) {
        if let Ok(t) = meta.modified() {
            self.newest = self.newest.max(Some(t));
        }
    }

    /// Whether untracked `path` counts as ignored, below a directory where
    /// `ignoring` holds.
    fn counts_ignored(&self, ignoring: Ignoring, path: &[u8], is_dir: bool) -> bool {
        ignoring == Ignoring::All || (ignoring == Ignoring::Match && self.is_ignored(path, is_dir))
    }

    /// Whether git ignores untracked `path`.
    fn is_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        let m = self.ignore.pattern_matching_relative_path(
            path.into(),
            Some(is_dir),
            gix::glob::pattern::Case::Sensitive,
        );
        m.is_some_and(|m| !m.pattern.is_negative())
    }
}

/// Base files and submodules at or below `path` (lower entry `lower`) that
/// upper doesn't have as a file (or, for a submodule, as anything).
fn deleted_below(
    store: &Store,
    upper: &Path,
    path: &[u8],
    lower: Lower,
    out: &mut BTreeSet<Vec<u8>>,
) -> Result<()> {
    let in_upper = fs::symlink_metadata(upper_path(upper, path));
    match lower {
        // Without a directory there, upper has nothing below: all of it is gone.
        Lower::Tree(_) if !in_upper.as_ref().is_ok_and(|m| m.is_dir()) => {
            all_below(store, path, lower, out)
        }
        Lower::Tree(tree) => {
            let table = store.tree(tree);
            for e in table.entries() {
                let child = join(path, table.name(e));
                deleted_below(store, upper, &child, Lower::of(e), out)?;
            }
        }
        Lower::Gitlink => {
            if in_upper.is_err() {
                out.insert(path.to_vec());
            }
        }
        Lower::File(_) => {
            // A directory there (recreated over the deleted file) doesn't
            // replace it.
            if !in_upper.is_ok_and(|m| !m.is_dir()) {
                out.insert(path.to_vec());
            }
        }
    }
    Ok(())
}

/// Every base file and submodule at or below `path` (lower entry `lower`).
fn all_below(store: &Store, path: &[u8], lower: Lower, out: &mut BTreeSet<Vec<u8>>) {
    match lower {
        Lower::Tree(tree) => {
            let table = store.tree(tree);
            for e in table.entries() {
                all_below(store, &join(path, table.name(e)), Lower::of(e), out);
            }
        }
        Lower::Gitlink | Lower::File(_) => {
            out.insert(path.to_vec());
        }
    }
}

/// What `gitfold list` shows of a workspace's changes (see `Status`).
#[derive(Clone, Debug, PartialEq)]
pub struct Counts {
    pub changed: usize,
    pub deleted: usize,
    pub ignored: usize,
    pub newest: Option<SystemTime>,
}

/// The counts of the workspace stored in `state`, without fetching (a base
/// not all here, in a partial clone, fails).
pub fn counts(store: &Store, state: &StateDir) -> Result<Counts> {
    let s = status_with(store, state, false)?;
    Ok(Counts {
        changed: s.changed.len(),
        deleted: s.deleted.len(),
        ignored: s.ignored,
        newest: s.newest,
    })
}

/// The newest modification time of the entries below `upper` (stat only, no
/// content read): when something was last written, created or removed there.
pub fn newest_in(upper: &Path) -> Option<SystemTime> {
    let mut newest = fs::symlink_metadata(upper).and_then(|m| m.modified()).ok();
    let mut dirs = vec![upper.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            newest = newest.max(meta.modified().ok());
            // Not into a repository held there (one entry, as for git).
            if meta.is_dir() && entry.file_name() != ".git" {
                dirs.push(entry.path());
            }
        }
    }
    newest
}

/// What the mounted gitfold tells `gitfold list` of a workspace
/// (`Request::List`), at once, from what it has.
#[derive(Clone, Debug, PartialEq)]
pub struct Told {
    /// The mount has it open (its directory was entered since mounting).
    pub open: bool,
    /// Its files changed, deleted and ignored as last counted, or why they
    /// can't be; `None`: not yet.
    pub counts: Option<std::result::Result<[usize; 3], String>>,
    /// When it last changed, as far as the mount knows: the newest entry of
    /// its upper when counted, or what a request changed in it since.
    pub last: Option<SystemTime>,
    /// It changed since it was counted (it is being counted again).
    pub stale: bool,
    /// How long ago it was counted, to the second.
    pub age: Duration,
    /// Its stored base when told (`base_as_written`), which counts not
    /// `stale` are of: for a reader later on (`parse_kept`).
    pub base: String,
}

/// The stored base of the workspace in `state`, as written there (empty if
/// it can't be read): what moves when the workspace is rebased or its
/// changes dropped while it isn't open, so counts of another are out of date.
pub fn base_as_written(state: &StateDir) -> String {
    let base = fs::read(state.dir.join(super::BASE)).unwrap_or_default();
    String::from_utf8_lossy(&base).trim().to_string()
}

/// The file the mounted gitfold keeps its list in for `gitfold list` to read
/// with nothing mounted: a line saying how it was left, then `list_line`s.
/// Dot-named: not a workspace's state.
pub fn kept_file(common_dir: &Path) -> PathBuf {
    super::state_root(common_dir).join(".counts")
}

/// The first line of `kept_file` written as the gitfold that kept it
/// unmounted: its lines are as things were left.
const KEPT_CLEAN: &str = "clean";
/// The first line of one written while mounted: if nothing is mounted now,
/// that gitfold died, and what changed after it wrote isn't known.
const KEPT_MOUNTED: &str = "mounted";

/// The text of `kept_file`: `report` (`list_line`s), written as the gitfold
/// unmounted (`clean`) or while it is mounted.
pub fn kept_text(clean: bool, report: &str) -> String {
    let left = match clean {
        true => KEPT_CLEAN,
        false => KEPT_MOUNTED,
    };
    format!("{left}\n{report}")
}

/// Drops what `kept_file` says of `branch`, whose workspace a command
/// changes or removes with nothing mounted (under the repository lock): its
/// counts are of it as it was, and one made for the branch again may have
/// the same base.
pub fn forget_kept(common_dir: &Path, branch: &str) {
    let file = kept_file(common_dir);
    let Ok(kept) = fs::read_to_string(&file) else {
        return;
    };
    let of_branch = |line: &&str| line.split('\t').next() == Some(branch);
    if !kept.lines().skip(1).any(|line| of_branch(&line)) {
        return;
    }
    let rest: String = (kept.split_inclusive('\n').enumerate())
        .filter(|(n, line)| *n == 0 || !of_branch(&line.trim_end_matches('\n')))
        .map(|(_, line)| line)
        .collect();
    // Not left saying what no longer holds, if it can't be put in place
    // (in place but its directory not synced will do).
    if crate::fsutil::replace(&file, rest.as_bytes()).is_err() {
        let _ = fs::remove_file(&file);
    }
}

/// What `kept_file` (its text `kept`) says of each workspace, by branch,
/// for `gitfold list` with nothing mounted; none if it isn't one this
/// gitfold reads. Counts are marked stale unless they are known to hold:
/// left by a gitfold that unmounted, not stale then, and of the base
/// `base_now` gives for the branch. Each one's `open` and `age` are of when
/// it was written: not to be read.
pub fn parse_kept(kept: &str, base_now: impl Fn(&str) -> String) -> Option<HashMap<String, Told>> {
    let (left, lines) = kept.split_once('\n')?;
    let clean = match left {
        KEPT_CLEAN => true,
        KEPT_MOUNTED => false,
        _ => return None,
    };
    let mut kept = parse_list(lines);
    for (branch, told) in &mut kept {
        told.stale |= !clean || base_now(branch) != told.base;
    }
    Some(kept)
}

/// A line of the answer to `Request::List`, a workspace's (branch names
/// hold no tab or newline): `branch TAB open TAB stale TAB changed TAB
/// deleted TAB ignored TAB last TAB why TAB age TAB base`, `open` and
/// `stale` as `0` or `1`, the counts all `-` if there are none, `last` in
/// nanoseconds since the epoch (`-` for none), `why` it can't be counted or
/// empty, `age` in seconds, `base` as stored (not told by a gitfold older
/// than the field: empty then). Fields may be added after these, and lines
/// of other kinds, told by an empty first field (`paused_line`), which this
/// one never has.
pub fn list_line(branch: &str, told: &Told) -> String {
    let (counts, why) = match &told.counts {
        Some(Ok([changed, deleted, ignored])) => {
            (format!("{changed}\t{deleted}\t{ignored}"), String::new())
        }
        Some(Err(why)) => ("-\t-\t-".to_string(), why.replace(['\t', '\n'], " ")),
        None => ("-\t-\t-".to_string(), String::new()),
    };
    let last = (told.last).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
    let last = last.map_or("-".to_string(), |d| d.as_nanos().to_string());
    let (open, stale, age) = (told.open as u8, told.stale as u8, told.age.as_secs());
    let base = told.base.replace(['\t', '\n'], " ");
    format!("{branch}\t{open}\t{stale}\t{counts}\t{last}\t{why}\t{age}\t{base}\n")
}

/// The workspaces in `report` (lines of `list_line`), by branch; lines it
/// can't read left out, fields it doesn't know ignored.
pub fn parse_list(report: &str) -> HashMap<String, Told> {
    let line = |line: &str| {
        let fields: Vec<_> = line.split('\t').collect();
        let [
            branch,
            open,
            stale,
            changed,
            deleted,
            ignored,
            last,
            why,
            age,
            ..,
        ] = fields[..]
        else {
            return None;
        };
        let flag = |f: &str| match f {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        };
        let counts = match (changed, why) {
            ("-", "") => None,
            ("-", why) => Some(Err(why.to_string())),
            _ => Some(Ok([
                changed.parse().ok()?,
                deleted.parse().ok()?,
                ignored.parse().ok()?,
            ])),
        };
        let last = match last {
            "-" => None,
            nanos => Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos.parse().ok()?)),
        };
        let told = Told {
            open: flag(open)?,
            counts,
            last,
            stale: flag(stale)?,
            age: Duration::from_secs(age.parse().ok()?),
            base: fields.get(9).copied().unwrap_or_default().to_string(),
        };
        Some((branch.to_string(), told))
    };
    report.lines().filter_map(line).collect()
}

/// Why following is paused, by branch, as the mounted gitfold keeps it:
/// the state it is of (`follow::pause_state`), and the note for `gitfold
/// list` (`None`: not paused).
pub type Paused = HashMap<String, (String, Option<String>)>;

/// A line of the answer to `Request::List` for a branch that follows its
/// parent, after the workspaces' (told from them by its empty first field):
/// `TAB branch TAB state TAB paused TAB note`, `paused` as `0` or `1`.
pub fn paused_line(branch: &str, state: &str, note: Option<&str>) -> String {
    let (paused, note) = (note.is_some() as u8, note.unwrap_or_default());
    let note = note.replace(['\t', '\n'], " ");
    format!("\t{branch}\t{state}\t{paused}\t{note}\n")
}

/// The branches in `report` whose lines are `paused_line`s.
pub fn parse_paused(report: &str) -> Paused {
    let line = |line: &str| {
        let ["", branch, state, paused, note, ..] = line.split('\t').collect::<Vec<_>>()[..] else {
            return None;
        };
        let note = match paused {
            "0" => None,
            "1" => Some(note.to_string()),
            _ => return None,
        };
        Some((branch.to_string(), (state.to_string(), note)))
    };
    report.lines().filter_map(line).collect()
}

#[cfg(test)]
mod counts_tests {
    use super::*;

    /// The lines of branches whose following may be paused are read apart
    /// from the workspaces', each by its own reader.
    #[test]
    fn paused_lines_beside_the_workspaces() {
        let told = Told {
            open: true,
            counts: Some(Ok([1, 0, 0])),
            last: None,
            stale: false,
            age: Duration::ZERO,
            base: String::new(),
        };
        let report = list_line("ui", &told)
            + &paused_line("ui", "a b - None", Some("conflict on a\tb.txt"))
            + &paused_line("api", "c d - None", None)
            + "\tlater\tstate\t2\tanother kind\n";
        assert_eq!(parse_list(&report).keys().collect::<Vec<_>>(), ["ui"]);
        let paused = parse_paused(&report);
        let ui = (
            "a b - None".to_string(),
            Some("conflict on a b.txt".to_string()),
        );
        assert_eq!(paused.get("ui"), Some(&ui));
        assert_eq!(paused.get("api"), Some(&("c d - None".to_string(), None)));
        assert_eq!(paused.len(), 2);
    }

    /// A list reads back as written: counts, none yet, why not; fields
    /// added later are ignored, a line it can't read is left out.
    #[test]
    fn list_round_trip() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123);
        let counted = Told {
            open: true,
            counts: Some(Ok([3, 1, 7])),
            last: Some(at),
            stale: true,
            age: Duration::from_secs(42),
            base: "1f2e3d".to_string(),
        };
        let not_yet = Told {
            open: true,
            counts: None,
            last: Some(at),
            stale: false,
            age: Duration::ZERO,
            base: "1f2e3d".to_string(),
        };
        let cannot = Told {
            open: false,
            counts: Some(Err("objects missing here".to_string())),
            last: None,
            stale: false,
            age: Duration::from_secs(3),
            base: String::new(),
        };
        let later = list_line("d", &counted).replace('\n', "\tnew field\n");
        let report = list_line("feature/a", &counted)
            + &list_line("b", &not_yet)
            + &list_line("c", &cannot)
            + &later
            + "broken line\n"
            + "e\t2\t0\t-\t-\t-\t-\t\t0\n";
        let list = parse_list(&report);
        assert_eq!(list.len(), 4);
        assert_eq!(list["feature/a"], counted);
        assert_eq!(list["b"], not_yet);
        assert_eq!(list["c"], cannot);
        assert_eq!(list["d"], counted);
    }

    /// What the mounted gitfold left for `list` with nothing mounted holds
    /// only if it unmounted, they weren't stale then, and the base is the
    /// same; a line an older gitfold wrote before, or a file of another
    /// kind, tells nothing for sure.
    #[test]
    fn kept_counts_hold_only_as_left() {
        let told = |stale, base: &str| Told {
            open: false,
            counts: Some(Ok([2, 0, 0])),
            last: None,
            stale,
            age: Duration::from_secs(1),
            base: base.to_string(),
        };
        let lines = list_line("same", &told(false, "b1"))
            + &list_line("moved", &told(false, "b2"))
            + &list_line("changed", &told(true, "b1"))
            + &list_line("gone", &told(false, "b1"))
            + "old\t0\t0\t2\t0\t0\t-\t\t1\n";
        let base_now = |branch: &str| match branch {
            "gone" => String::new(),
            _ => "b1".to_string(),
        };
        let stale = |text: String| {
            let kept = parse_kept(&text, base_now)?;
            let mut stale: Vec<_> = kept.iter().filter(|(_, t)| t.stale).collect();
            stale.sort_by_key(|(branch, _)| branch.as_str());
            assert_eq!(kept["same"].counts, Some(Ok([2, 0, 0])));
            Some(
                stale
                    .iter()
                    .map(|(b, _)| b.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        };
        assert_eq!(
            stale(kept_text(true, &lines)).as_deref(),
            Some("changed gone moved old")
        );
        assert_eq!(
            stale(kept_text(false, &lines)).as_deref(),
            Some("changed gone moved old same")
        );
        assert_eq!(stale(format!("another kind\n{lines}")), None);
        assert!(parse_kept("", base_now).is_none());
    }
}
