//! Filling a worktree's untracked cache (the index's `UNTR` extension) by
//! running `git status` there once, after its prewarm walk.
//!
//! Git keeps an untracked cache it finds in the index unless
//! `core.untrackedCache` is false, and serves `git status` from it: it lists
//! only the directories whose mtime changed instead of every directory (on
//! Chromium, 2.5 s to 1.0 s cold and 0.8 s to 0.37 s warm). Claude Code's scan
//! after every Bash command (`git --no-optional-locks status`) uses it, but
//! never writes the index, so it never fills the cache itself, nor refreshes
//! stat data that went stale (an index written with other inodes re-hashes
//! every file on each such scan). A snapshot's index is written anew at every
//! open, so only gitfold can fill it.
//!
//! git runs on a copy of the index (`GIT_INDEX_FILE`), not holding the
//! worktree's `index.lock` for the scan, so a git command run there meanwhile
//! isn't refused with "index.lock exists". The copy then replaces the index
//! only if the index wasn't changed meanwhile, by an atomic exchange that
//! doesn't take the lock either (see `Fill::swap`).

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;

use super::cmd;
use crate::fsutil;

/// Name of the copy git updates, in the admin directory.
const COPY: &str = "index.gitfold-untracked";
/// The lock git takes on the copy.
const COPY_LOCK: &str = "index.gitfold-untracked.lock";

/// What tells one version of a file from another: git replaces the index by
/// a rename, so each version is another inode. Not the ctime: linking the
/// copy changes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Version {
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

fn version(path: &Path) -> io::Result<Version> {
    let m = fs::symlink_metadata(path)?;
    Ok(Version {
        ino: m.ino(),
        size: m.size(),
        mtime: (m.mtime(), m.mtime_nsec()),
    })
}

/// A fill (or a drop) being made: the copy of the index git updates.
pub struct Fill {
    admin: PathBuf,
    /// The copy git updates, `<admin>/index.gitfold-untracked`.
    copy: PathBuf,
    /// The index the copy was taken of.
    taken: Version,
    /// The copy before git ran (the index itself while linked).
    copied: Version,
}

/// Whether no cache is filled in worktree `admin`: `core.untrackedCache` is
/// false (git would drop it; unset or `keep`, git keeps one it finds in the
/// index, and `--type=bool` refuses `keep`), or `core.fsmonitor` is set (the
/// fill runs git without it, a hook watching the mount keeping it busy, and
/// the index git writes then would lose the fsmonitor's token).
pub fn disabled(admin: &Path) -> bool {
    let config = |args: &[&str]| {
        cmd::command_in_other(admin).and_then(|mut git| cmd::output_of(&mut git, args, None))
    };
    let cache = config(&["config", "--type=bool", "core.untrackedCache"]);
    let fsmonitor = config(&["config", "core.fsmonitor"]);
    let off = |v: &[u8]| {
        matches!(
            v.to_ascii_lowercase().as_slice(),
            b"" | b"false" | b"no" | b"off" | b"0"
        )
    };
    cache.is_ok_and(|v| v.trim_ascii() == b"false") || fsmonitor.is_ok_and(|v| !off(v.trim_ascii()))
}

/// Drops the untracked cache from the index of worktree `admin`, moved to
/// another work tree path (a fork's copy, or a workspace registered anew at
/// another mount point). git stamps the cache with its work tree's path, and
/// with another path every `git status` warns "untracked cache is disabled on
/// this system or location" until a cache is written anew, which Claude
/// Code's scan never does. A fill replaces such a cache too (git's
/// `core.untrackedCache=true`), but only after the walk, and never with
/// `--prewarm none`. git's own `update-index --no-untracked-cache`, on the
/// index itself under its lock (nobody works in the worktree yet), with the
/// work tree left alone: it may be in this daemon's mount.
pub fn drop_moved(admin: &Path) -> Result<()> {
    let index = admin.join("index");
    let Ok(was) = fs::metadata(&index).and_then(|m| m.modified()) else {
        return Ok(());
    };
    let mut git = cmd::command_in_other(admin)?;
    git.arg("--work-tree").arg(admin).args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "update-index",
        "--no-untracked-cache",
    ]);
    cmd::output_of(&mut git, &[], None)?;
    // git rechecks entries changed in the index's own mtime tick (racily
    // clean); it can't here, with no work tree to `lstat`, so the index keeps
    // its mtime, and they stay rechecked.
    fs::File::options()
        .write(true)
        .open(&index)?
        .set_modified(was)?;
    Ok(())
}

impl Fill {
    /// Takes a copy of the index of worktree `admin` for git to update (a
    /// hard link: git replaces the copy by a rename, never writing into it),
    /// unless there is no index. What an earlier fill left goes first (the
    /// copy, and its lock: git would leave the copy alone, filling nothing).
    /// Not when `disabled`.
    pub fn prepare(admin: &Path) -> Result<Option<Fill>> {
        let index = admin.join("index");
        let copy = admin.join(COPY);
        fsutil::remove_if_exists(&copy)?;
        fsutil::remove_if_exists(&admin.join(COPY_LOCK))?;
        let taken = match version(&index) {
            Ok(v) => v,
            Err(e) if fsutil::not_found(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if let Err(e) = fs::hard_link(&index, &copy)
            && (fsutil::not_found(&e) || !fsutil::copy_with_mtime(&index, &copy)?)
        {
            return Ok(None);
        }
        Ok(Some(Fill {
            admin: admin.to_path_buf(),
            taken,
            copied: version(&copy)?,
            copy,
        }))
    }

    /// `git status` in worktree `root`, on the copy: it scans as Claude Code's
    /// scan does (`--untracked-files=normal`; the cache is kept per mode) and
    /// writes the copy with the cache filled and stat data refreshed. The copy
    /// becomes the index, so git writes it as the repository has it configured
    /// (a split index's shared part goes next to it, in the admin directory).
    /// Without hooks or an fsmonitor (a hook-based one would watch the mount,
    /// keeping it busy), and without fetching objects a partial clone lacks
    /// (git 2.44+).
    pub fn command(&self, root: &Path) -> Result<Command> {
        let mut git = cmd::in_workspace(root)?;
        git.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(["-c", "core.untrackedCache=true"])
        .args(["status", "--porcelain", "--untracked-files=normal"])
        // Not into submodules: their gits would use the mount (counted as its
        // users), and the cache is the superproject's.
        .arg("--ignore-submodules=all")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_OPTIONAL_LOCKS");
        Ok(self.on_copy(git))
    }

    fn on_copy(&self, mut git: Command) -> Command {
        git.env("GIT_INDEX_FILE", &self.copy)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        git
    }

    /// After git succeeded: puts the copy in place of the index if git changed
    /// it and nobody changed the index meanwhile. Returns whether it did. On an
    /// error the copy stays (it may hold the index git wrote meanwhile; the
    /// next fill removes it).
    pub fn install(self) -> io::Result<bool> {
        let swapped = self.swap();
        match swapped {
            Ok(_) => self.abandon(),
            Err(_) => {
                let _ = fs::remove_file(self.admin.join(COPY_LOCK));
            }
        }
        swapped
    }

    fn swap(&self) -> io::Result<bool> {
        let index = self.admin.join("index");
        let lock = self.admin.join("index.lock");
        // Untouched by git (the cache was there and nothing was stale), or
        // the index changed or is being changed (git's lock): nothing to do.
        let is = |path: &Path, was: Version| version(path).is_ok_and(|v| v == was);
        let unchanged = |path: &Path| is(path, self.taken);
        if is(&self.copy, self.copied) || !unchanged(&index) || lock.exists() {
            return Ok(false);
        }
        // Exchanged, without git's lock: git takes `index.lock` as a command
        // starts and fails at once if it is taken, and the fill is a git the
        // user didn't start, so it never holds the lock (git's own rule for
        // background tools, `--no-optional-locks`). What the exchange
        // displaced tells whether git wrote an index just before: then it
        // goes back, unless git wrote a newer one over ours meanwhile; what
        // the exchange back displaced tells that. Accepted: a git that reads
        // the index in that window of a few syscalls reads ours, without the
        // change just written, and may write that back.
        let ours = version(&self.copy)?;
        match exchange(&self.copy, &index) {
            Ok(()) if unchanged(&self.copy) => Ok(true),
            Ok(()) => {
                if is(&index, ours) {
                    exchange(&self.copy, &index)?;
                    if !is(&self.copy, ours) {
                        // The newer one, displaced: back in.
                        exchange(&self.copy, &index)?;
                    }
                }
                Ok(false)
            }
            // The file system can't exchange (NFS): not under git's lock
            // either (see above), so not filled.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) => {
                Err(io::Error::other(format!(
                    "not filled: the file system can't exchange files atomically ({e})"
                )))
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the copy (and the lock git takes on it, if it was killed
    /// holding it); git failed or was stopped, or the copy is in place.
    pub fn abandon(&self) {
        let _ = fs::remove_file(self.admin.join(COPY_LOCK));
        let _ = fs::remove_file(&self.copy);
    }
}

/// Exchanges files `a` and `b` atomically (`renameat2`, `RENAME_EXCHANGE`).
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (a, b) = (c(a)?, c(b)?);
    // SAFETY: two valid NUL-terminated paths; the syscall rather than glibc's
    // wrapper, which needs glibc 2.28 headers at build time.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    match done {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gitfold-untracked-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn admin(name: &str) -> PathBuf {
        let dir = scratch(name);
        fs::write(dir.join("index"), b"one").unwrap();
        dir
    }

    /// What git does to the copy: writes a new file, renamed over it.
    fn rewrite(dir: &Path) {
        let new = dir.join("new");
        fs::write(&new, b"two").unwrap();
        fs::rename(&new, dir.join(COPY)).unwrap();
    }

    /// The copy git rewrote replaces the index.
    #[test]
    fn installs_a_rewritten_copy() {
        let dir = admin("installs");
        let fill = Fill::prepare(&dir).unwrap().unwrap();
        rewrite(&dir);
        assert!(fill.install().unwrap());
        assert_eq!(fs::read(dir.join("index")).unwrap(), b"two");
        assert!(!dir.join(COPY).exists());
        assert!(!dir.join("index.lock").exists());
    }

    /// An index changed after the copy was taken stays, as does one git
    /// holds the lock of; an untouched copy isn't written.
    #[test]
    fn keeps_an_index_changed_meanwhile() {
        // Changed meanwhile (git replaced it).
        let dir = admin("changed");
        let fill = Fill::prepare(&dir).unwrap().unwrap();
        rewrite(&dir);
        let other = dir.join("other");
        fs::write(&other, b"git's").unwrap();
        fs::rename(&other, dir.join("index")).unwrap();
        assert!(!fill.install().unwrap());
        assert_eq!(fs::read(dir.join("index")).unwrap(), b"git's");
        assert!(!dir.join("index.lock").exists());
        assert!(!dir.join(COPY).exists());
        // Locked by git.
        let dir = admin("locked");
        let fill = Fill::prepare(&dir).unwrap().unwrap();
        rewrite(&dir);
        fs::write(dir.join("index.lock"), b"").unwrap();
        assert!(!fill.install().unwrap());
        assert_eq!(fs::read(dir.join("index")).unwrap(), b"one");
        assert!(dir.join("index.lock").exists());
        // Untouched by git.
        let dir = admin("untouched");
        let fill = Fill::prepare(&dir).unwrap().unwrap();
        assert!(!fill.install().unwrap());
        assert_eq!(fs::read(dir.join("index")).unwrap(), b"one");
        assert!(!dir.join(COPY).exists());
    }

    /// No index, nothing to fill.
    #[test]
    fn no_index_no_fill() {
        let dir = scratch("none");
        assert!(Fill::prepare(&dir).unwrap().is_none());
    }
}
