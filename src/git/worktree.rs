//! Linked-worktree registrations, so git commands run inside the mount work
//! without a checkout: snapshots (detached HEAD, synthesized index, see
//! `index`) and workspaces (HEAD on the branch, index written once). Also the
//! workspace helpers shared by the daemon and the management commands:
//! `refs/gitfold/<id>` base pins, whether git is busy in a worktree, and
//! workspace ids.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use gix::ObjectId;

use crate::fsutil;

/// Snapshot registrations are named `<SNAPSHOT_PREFIX><rev>`, the rev of the
/// name `@<rev>` with bytes other than `[A-Za-z0-9_-]` as `%XX`: one per
/// name, so names of one commit don't share an index (git stamps its
/// untracked cache with the work tree's path, warning at any other). git reads
/// a worktree's HEAD as ref `worktrees/<name>/HEAD` (`git gc` keeps its
/// commit), so the name must be valid in a ref: no `..`, `~`, `.lock`. Before
/// 0.7 they were named after the commit (`gitfold-<12 hex digits>`).
const SNAPSHOT_PREFIX: &str = "gitfold-@";
const OLD_SNAPSHOT_PREFIX: &str = "gitfold-";
const OLD_SNAPSHOT_HEX: usize = 12;

/// Creates the registration of snapshot `@<rev>` with a detached HEAD at
/// `commit` and the given serialized index. Returns the admin dir; the mount's
/// `.git` file must point at it.
pub fn register(
    common_dir: &Path,
    rev: &str,
    commit: &ObjectId,
    index: &[u8],
    gitfile: &Path,
) -> Result<PathBuf> {
    let head = format!("{commit}\n");
    let dir = match snapshot_registration(common_dir, rev)? {
        // Registered for another commit (the marker says which; HEAD may
        // have moved in it): what git left for that one (ORIG_HEAD,
        // BISECT_START, …) goes with it, but not the reflog, which keeps
        // commits made in it from git's garbage collection.
        Some(dir) if fs::read(dir.join(MARKER)).ok().as_deref() != Some(head.as_bytes()) => {
            clear(&dir, &["logs"])?;
            dir
        }
        Some(dir) => dir,
        None => snapshot_admin_dir(common_dir, rev),
    };
    let index = |path: &Path| fsutil::write_atomic(path, index);
    write_admin(&dir, gitfile, index, &head)?;
    Ok(dir)
}

/// The admin directory of snapshot `@<rev>`'s registration, if there is one;
/// refused if a worktree gitfold didn't make has its name (the user's: neither
/// written over nor deleted).
pub fn snapshot_registration(common_dir: &Path, rev: &str) -> Result<Option<PathBuf>> {
    let dir = snapshot_admin_dir(common_dir, rev);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if fsutil::not_found(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    anyhow::ensure!(
        ours(&dir)?,
        "{} isn't gitfold's: a worktree of that name is in the way of snapshot @{rev}",
        dir.display()
    );
    Ok(Some(dir))
}

/// Admin directory of the registration of snapshot `@<rev>`. A name longer
/// than `SNAPSHOT_NAME_MAX` (a file name has at most 255 bytes; escaping
/// triples some) is cut there and ends in `+` and a hash of the rev (`+` is
/// escaped in others).
pub fn snapshot_admin_dir(common_dir: &Path, rev: &str) -> PathBuf {
    let mut name = SNAPSHOT_PREFIX.to_string();
    for b in rev.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => name.push(b as char),
            _ => name.push_str(&format!("%{b:02X}")),
        }
    }
    if name.len() > SNAPSHOT_NAME_MAX {
        // The same in every build (a removal unmounted finds it).
        let hash = crate::inode::fnv1a(rev.as_bytes());
        name.truncate(SNAPSHOT_NAME_MAX - 17);
        name.push_str(&format!("+{hash:016x}"));
    }
    common_dir.join("worktrees").join(name)
}

const SNAPSHOT_NAME_MAX: usize = 200;

/// Registers a workspace on `branch` with admin directory `dir` (see
/// `StateDir::admin`). HEAD and the index belong to git once the worktree exists,
/// so they are only written when it is new or incomplete (`index` is called
/// then, to put the index at the path it is given); otherwise this just points
/// `gitdir` at the current mount path. Returns whether it pointed elsewhere
/// before (the mount point changed): the index then holds what git recorded
/// for another path (see `untracked::drop_moved`).
pub fn register_branch(
    dir: &Path,
    branch: &str,
    gitfile: &Path,
    index: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<bool> {
    if is_registered(dir) {
        let line = gitdir_line(gitfile);
        let moved = fs::read(dir.join("gitdir")).ok().as_deref() != Some(line.as_bytes());
        write_gitdir(dir, gitfile)?;
        return Ok(moved);
    }
    write_admin(dir, gitfile, index, &format!("ref: refs/heads/{branch}\n"))?;
    Ok(false)
}

/// Whether admin directory `dir` holds a complete registration:
/// `register_branch` leaves its HEAD and index alone then.
pub fn is_registered(dir: &Path) -> bool {
    dir.join("HEAD").exists() && dir.join("index").exists()
}

/// Deletes what admin directory `dir` holds but `keep` and its marks
/// (`made_by_us`): deleted last, if a deletion is cut short the rest is still
/// gitfold's (removed or written over next time).
fn clear(dir: &Path, keep: &[&str]) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if [MARKER, "locked"].iter().chain(keep).any(|k| name == *k) {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => fs::remove_dir_all(entry.path())?,
            false => fs::remove_file(entry.path())?,
        }
    }
    Ok(())
}

/// Deletes the snapshot registration with admin directory `dir`, its marks
/// last (see `clear`). Nothing to do if it is gone.
pub fn remove_snapshot_admin(dir: &Path) -> std::io::Result<()> {
    let removing = || {
        clear(dir, &[])?;
        // `locked` first: without it, the marker still says gitfold's.
        fsutil::remove_if_exists(&dir.join("locked"))?;
        fsutil::remove_if_exists(&dir.join(MARKER))?;
        fs::remove_dir(dir)
    };
    match removing() {
        Err(e) if fsutil::not_found(&e) => Ok(()),
        done => done,
    }
}

/// Writes a worktree admin directory. HEAD goes last: git (and
/// `register_branch`) treat a directory with HEAD as a worktree, so a crash
/// earlier leaves something that is rewritten next time instead of a worktree
/// without an index.
fn write_admin(
    dir: &Path,
    gitfile: &Path,
    index: impl FnOnce(&Path) -> std::io::Result<()>,
    head: &str,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    // First: it marks the directory gitfold's (`made_by_us`), and says what
    // it was registered for (HEAD moves with what git does in it). Not
    // atomic: a temporary file first would leave the directory unmarked.
    fs::write(dir.join(MARKER), head)?;
    // Keeps `git worktree prune` from deleting the entry while unmounted.
    fsutil::write_atomic(&dir.join("locked"), LOCKED)?;
    fsutil::write_atomic(&dir.join("commondir"), b"../..\n")?;
    write_gitdir(dir, gitfile)?;
    index(&dir.join("index"))?;
    fsutil::write_atomic(&dir.join("HEAD"), head.as_bytes())?;
    Ok(())
}

/// Points the registration with admin directory `dir` at the mount's `.git`
/// file `gitfile`.
fn write_gitdir(dir: &Path, gitfile: &Path) -> std::io::Result<()> {
    fsutil::write_atomic(&dir.join("gitdir"), gitdir_line(gitfile).as_bytes())
}

/// The content of `gitdir` for `.git` file `gitfile`.
fn gitdir_line(gitfile: &Path) -> String {
    format!("{}\n", gitfile.display())
}

/// Keeps `commit` reachable for `git gc` with ref `name` (a workspace's base is
/// not otherwise referenced once its branch moves on). Goes through `git
/// update-ref`, which handles every ref backend (files, packed, reftable).
pub fn pin(common_dir: &Path, name: &str, commit: &ObjectId) -> Result<()> {
    set_ref(common_dir, name, commit, None, "gitfold: workspace base")
}

/// Points ref `name` at `commit`, with reflog message `why`; with `old`,
/// only if it is there (refused if it moved meanwhile).
pub fn set_ref(
    common_dir: &Path,
    name: &str,
    commit: &ObjectId,
    old: Option<&ObjectId>,
    why: &str,
) -> Result<()> {
    let (commit, old) = (commit.to_string(), old.map(ObjectId::to_string));
    let mut args = vec!["update-ref", "-m", why, name, &commit];
    args.extend(old.as_deref());
    super::cmd::output(common_dir, &args).map(drop)
}

/// Deletes ref `name` (a workspace's base pin, say), if it exists.
pub fn unpin(common_dir: &Path, name: &str) -> Result<()> {
    if crate::git::resolve(name).is_err() {
        return Ok(());
    }
    super::cmd::run(common_dir, &["update-ref", "-d", name])
}

/// The ref keeping workspace `id`'s base from `git gc`.
pub fn pin_ref(id: &str) -> String {
    format!("refs/gitfold/{id}")
}

/// Files in a worktree's admin directory that mean a git operation is under
/// way, or stopped half-way waiting for the user (conflicts, `rebase -i`,
/// `bisect`). A rebase's first: `git_busy` names the first found, and a lock
/// another git holds says nothing of a rebase under way.
const BUSY: [&str; 9] = [
    "rebase-merge",
    "rebase-apply",
    "index.lock",
    "HEAD.lock",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "sequencer",
];

/// Why git is not idle in the worktree with admin directory `admin` on
/// `branch`, if it isn't: HEAD elsewhere (detached for a rebase or bisect, or
/// switched away), an operation running or stopped half-way, or a ref locked.
pub fn git_busy(common_dir: &Path, admin: &Path, branch: &str) -> Option<GitBusy> {
    let head = fs::read_to_string(admin.join("HEAD")).unwrap_or_default();
    if head.trim() != format!("ref: refs/heads/{branch}") {
        return Some(GitBusy::HeadElsewhere {
            branch: branch.to_string(),
            head: head.trim().to_string(),
        });
    }
    let exists = |p: PathBuf| fs::symlink_metadata(p).is_ok();
    if let Some(f) = BUSY.iter().find(|f| exists(admin.join(f))) {
        return Some(GitBusy::Operation(f));
    }
    let ref_lock = format!("refs/heads/{branch}.lock");
    (exists(common_dir.join(ref_lock)) || exists(common_dir.join("packed-refs.lock")))
        .then_some(GitBusy::RefLocked)
}

/// Why git is not idle in a worktree (see `git_busy`).
#[derive(Debug, PartialEq, Eq)]
pub enum GitBusy {
    /// HEAD is not on the branch (detached for a rebase or bisect, switched).
    HeadElsewhere { branch: String, head: String },
    /// An operation running or stopped half-way: the file that says so.
    Operation(&'static str),
    /// A ref is locked: git is updating it right now.
    RefLocked,
}

impl std::fmt::Display for GitBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitBusy::HeadElsewhere { branch, head } => {
                write!(f, "its HEAD is not on {branch} ({head})")
            }
            GitBusy::Operation(file) => write!(f, "a git operation is in progress ({file})"),
            GitBusy::RefLocked => write!(f, "a ref is locked"),
        }
    }
}

/// Where `branch` is checked out, but in the worktree with admin directory
/// `except`: git allows one checkout per branch. A worktree in the middle
/// of a rebase or bisect of the branch (detached meanwhile) counts too, as
/// for git. Said as "the main worktree" or the worktree's path (its name if
/// that can't be read).
pub fn checked_out(common_dir: &Path, branch: &str, except: Option<&Path>) -> Option<String> {
    let full = format!("refs/heads/{branch}");
    let head = format!("ref: {full}");
    let reads = |dir: &Path, file: &str, want: &str| {
        fs::read_to_string(dir.join(file)).is_ok_and(|s| s.trim() == want)
    };
    let is_ours = |dir: &Path| {
        reads(dir, "HEAD", &head)
            || reads(dir, "rebase-merge/head-name", &full)
            || reads(dir, "rebase-apply/head-name", &full)
            || reads(dir, "BISECT_START", branch)
    };
    // A bare repository's HEAD names a branch but checks nothing out.
    if !crate::git::is_bare() && is_ours(common_dir) {
        return Some("the main worktree".into());
    }
    let worktrees = fs::read_dir(common_dir.join("worktrees")).ok()?;
    worktrees.flatten().find_map(|w| {
        let name = w.file_name().to_string_lossy().into_owned();
        (Some(w.path().as_path()) != except && is_ours(&w.path())).then(|| {
            // Relative to the registration with `worktree.useRelativePaths`
            // (resolved by name only: no filesystem access, which on a
            // workspace's path would be a request to this very mount).
            fs::read_to_string(w.path().join("gitdir")).map_or(name, |g| {
                let mut path = PathBuf::new();
                for part in w.path().join(g.trim()).components() {
                    match part {
                        std::path::Component::ParentDir => {
                            path.pop();
                        }
                        std::path::Component::CurDir => {}
                        part => path.push(part),
                    }
                }
                path.pop(); // the `.git` file
                path.to_string_lossy().into_owned()
            })
        })
    })
}

/// Whether `dir` (in `<common>/worktrees/`) is a snapshot registration: named
/// so (see `SNAPSHOT_PREFIX`; also as before 0.7), and gitfold's (marked,
/// see `made_by_us`, or empty: a crash), not a worktree the user named alike.
pub fn is_snapshot_registration(dir: &Path) -> std::io::Result<bool> {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    Ok((name.starts_with(SNAPSHOT_PREFIX) && ours(dir)?)
        || (is_old_snapshot_registration(&name) && made_by_us(dir)))
}

/// Whether the registration in `dir` is gitfold's: marked before anything else
/// is written (`write_admin`), or empty, left by a crash before that.
fn ours(dir: &Path) -> std::io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none() || made_by_us(dir))
}

/// Whether the registration in `dir` was written by gitfold: marked
/// (`MARKER`), or, before 0.7, locked with gitfold's reason (`git worktree
/// unlock` deletes that, so it doesn't mark newer ones).
fn made_by_us(dir: &Path) -> bool {
    dir.join(MARKER).exists() || fs::read(dir.join("locked")).is_ok_and(|l| l == LOCKED)
}

/// The file that marks an admin directory gitfold's, written first.
const MARKER: &str = "gitfold";

/// The registration of `commit` made before 0.7, if there is one (and
/// gitfold's). The daemon deletes those as it mounts (see
/// `remove_old_snapshot_registrations`); for a removal until then.
pub fn old_snapshot_registration(common_dir: &Path, commit: &ObjectId) -> Option<PathBuf> {
    let hex = commit.to_hex_with_len(OLD_SNAPSHOT_HEX);
    let dir = (common_dir.join("worktrees")).join(format!("{OLD_SNAPSHOT_PREFIX}{hex}"));
    made_by_us(&dir).then_some(dir)
}

/// Whether `name` is a snapshot registration named after its commit, as
/// before 0.7 (`gitfold-<12 hex digits>`).
fn is_old_snapshot_registration(name: &str) -> bool {
    name.strip_prefix(OLD_SNAPSHOT_PREFIX).is_some_and(|hex| {
        hex.len() == OLD_SNAPSHOT_HEX && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Deletes the snapshot registrations named as before 0.7: snapshots are
/// registered per name now, so nothing opens them again, and `locked` keeps
/// `git worktree prune` from deleting them. For the daemon as it mounts.
/// Returns how many it deleted.
pub fn remove_old_snapshot_registrations(common_dir: &Path) -> Result<usize> {
    remove_snapshot_registrations(common_dir, |dir| {
        // gitfold's, not a worktree the user named so.
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        Ok(is_old_snapshot_registration(&name) && made_by_us(dir))
    })
}

/// Deletes the admin directories in `<common>/worktrees/` that `which`
/// picks, each on its own: one that can't be checked or deleted keeps no
/// other (all failures reported together). Returns how many it deleted.
pub fn remove_snapshot_registrations(
    common_dir: &Path,
    which: impl Fn(&Path) -> std::io::Result<bool>,
) -> Result<usize> {
    let entries = match fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries,
        // None yet: nothing registered.
        Err(e) if fsutil::not_found(&e) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let (mut removed, mut failed) = (0, Vec::new());
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                failed.push(e.to_string());
                continue;
            }
        };
        match which(&path) {
            Ok(true) => {}
            Ok(false) => continue,
            // Deleted meanwhile (another prune).
            Err(e) if fsutil::not_found(&e) => continue,
            Err(e) => {
                failed.push(format!("{}: {e}", path.display()));
                continue;
            }
        }
        match remove_snapshot_admin(&path) {
            Ok(()) => removed += 1,
            Err(e) => failed.push(format!("{}: {e}", path.display())),
        }
    }
    anyhow::ensure!(
        failed.is_empty(),
        "removed {removed}, not {}",
        failed.join("; ")
    );
    Ok(removed)
}

/// Refuses (a git operation in progress, `Refusal::Changes`) if git is busy in
/// the workspace of `branch`, with registration `admin`; `then` says what to
/// do once it is done.
pub fn refuse_if_busy(common_dir: &Path, admin: &Path, branch: &str, then: &str) -> Result<()> {
    match admin
        .exists()
        .then(|| git_busy(common_dir, admin, branch))
        .flatten()
    {
        Some(why) => {
            Err(crate::refusal::Refusal::Changes.error(format!("{branch}: {why}; {then}")))
        }
        None => Ok(()),
    }
}

/// Content of a registration's `locked` file, written by gitfold.
const LOCKED: &[u8] = b"managed by gitfold\n";

#[cfg(test)]
mod tests {
    use super::*;

    /// One registration per name: escaped, and cut with a hash when long.
    #[test]
    fn snapshot_admin_dirs() {
        let name = |rev: &str| {
            let dir = snapshot_admin_dir(Path::new("/c"), rev);
            dir.file_name().unwrap().to_string_lossy().into_owned()
        };
        assert_eq!(name("main"), "gitfold-@main");
        assert_eq!(name("origin/main"), "gitfold-@origin%2Fmain");
        assert_eq!(name("v1~2"), "gitfold-@v1%7E2");
        // Valid in a ref (`worktrees/<name>/HEAD`): no `..`, `.lock`, `~`.
        assert_eq!(name("a..b.lock"), "gitfold-@a%2E%2Eb%2Elock");
        assert!(name(&"a/".repeat(100)).contains('+'));
        let long = "a/".repeat(100);
        assert_eq!(name(&long).len(), SNAPSHOT_NAME_MAX);
        assert_ne!(name(&long), name(&format!("{long}b")));
        assert!(name(&long).starts_with(SNAPSHOT_PREFIX));
        assert!(is_old_snapshot_registration("gitfold-0123456789ab"));
        assert!(!is_old_snapshot_registration("gitfold-ws-x"));
    }
}
