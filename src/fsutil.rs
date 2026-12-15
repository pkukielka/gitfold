//! File helpers with nothing gitfold-specific in them: writing a file
//! atomically, setting times without following symlinks, copying a tree with
//! its modes and times.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

/// Replaces `path` with `data` atomically (a temporary file renamed over it),
/// durably: the data synced before the rename, so a power loss leaves the old
/// file or the new one, never an empty one; the directory after it, so once
/// this returns the new one stays (what is done next may count on it).
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let (_, synced) = replace(path, data)?;
    synced
}

/// `write_atomic`, returning the new file, open for appending, once it is in
/// place: the file written is the one renamed there, so nothing reopens `path`
/// (an open that could fail once the old file is gone). With it, whether the
/// directory was synced after: the file is in place even if that failed.
pub fn replace(path: &Path, data: &[u8]) -> io::Result<(fs::File, io::Result<()>)> {
    // A name of this writer's own: two replacing the same file at once (hooks
    // of parallel agents) each rename a whole file, the last one winning. One
    // a crashed writer left (its PID reused since) is overwritten.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".gitfold-tmp.{}.{seq}", std::process::id()));
    let tmp = path.with_file_name(name);
    let written = (|| -> io::Result<fs::File> {
        let mut file = fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, data)?;
        file.sync_all()?;
        // Appending from now on, as a log opened to append to.
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::rename(&tmp, path)?;
        Ok(file)
    })();
    let file = written.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok((file, sync_parent(path)))
}

/// Moves file `src` to `dst`, durably: as `write_atomic`, for a file already
/// written. Across filesystems, copied that way, with its mtime, as a rename
/// keeps it.
pub fn rename_synced(src: &Path, dst: &Path) -> io::Result<()> {
    let file = fs::File::open(src)?;
    file.sync_all()?;
    match fs::rename(src, dst) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let modified = file.metadata()?.modified()?;
            let (copy, synced) = replace(dst, &fs::read(src)?)?;
            copy.set_modified(modified)?;
            synced?;
            fs::remove_file(src)
        }
        Err(e) => Err(e),
        Ok(()) => sync_parent(dst),
    }
}

/// Syncs the directory holding `path`: its entries (a rename into it) are on
/// disk once this returns.
pub fn sync_parent(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::File::open(dir)?.sync_all()
}

/// Whether `e` means there is nothing at a path: not found, or a component of
/// it isn't a directory.
pub fn not_found(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR)
}

/// Copies file `from` to `to`, with its modification time. For a git index:
/// git takes entries changed within the index's own timestamp as racily
/// clean, rechecking them, so a copy must keep it. Returns false, copying
/// nothing, if there is no `from`.
pub fn copy_with_mtime(from: &Path, to: &Path) -> io::Result<bool> {
    let mut from = match fs::File::open(from) {
        Ok(file) => file,
        Err(e) if not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let meta = from.metadata()?;
    let mut to = fs::File::create(to)?;
    io::copy(&mut from, &mut to)?;
    to.set_modified(meta.modified()?)?;
    // And its mode, as `fs::copy` keeps it (a shared repository's group bits).
    to.set_permissions(meta.permissions())?;
    Ok(true)
}

/// Removes file `path`, if there is one.
pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if !not_found(&e) => Err(e),
        _ => Ok(()),
    }
}

/// Sets `path`'s access and modification times (`None`: left as they are),
/// not following a symlink.
pub fn set_times(
    path: &Path,
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
) -> io::Result<()> {
    let times = [timespec(atime), timespec(mtime)];
    let path =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: a valid path and two timespecs.
    if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn timespec(t: Option<SystemTime>) -> libc::timespec {
    match t.map(|t| t.duration_since(UNIX_EPOCH)) {
        Some(Ok(d)) => libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as _,
        },
        // Before 1970: negative seconds, and nanoseconds counted forward.
        Some(Err(e)) => {
            let d = e.duration();
            let (secs, nanos) = (d.as_secs() as libc::time_t, d.subsec_nanos());
            match nanos {
                0 => libc::timespec {
                    tv_sec: -secs,
                    tv_nsec: 0,
                },
                n => libc::timespec {
                    tv_sec: -secs - 1,
                    tv_nsec: (1_000_000_000 - n) as _,
                },
            }
        }
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
    }
}

/// Gives `path` the access and modification times in `meta`.
fn copy_times(path: &Path, meta: &fs::Metadata) -> Result<()> {
    set_times(path, meta.accessed().ok(), meta.modified().ok())
        .with_context(|| format!("setting the times of {}", path.display()))
}

/// What `copy_tree` does with a file its owner can't read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    /// Reads it with the owner's read bit set meanwhile: for a tree nothing
    /// else uses at the time (a workspace's upper, under its lock).
    Lift,
    /// Leaves it out of the copy, and the source as it is (a tree others may
    /// be using).
    Skip,
}

/// Copies directory `src` to new directory `dst`: files, symlinks and
/// directories, with their modes and times, leaving out what `skip` says
/// (given the path relative to `src`). Anything else (a socket, a device) is
/// an error.
pub fn copy_tree(
    src: &Path,
    dst: &Path,
    skip: &dyn Fn(&Path) -> bool,
    unreadable: Unreadable,
) -> Result<()> {
    copy_below(src, dst, Path::new(""), skip, unreadable)
}

fn copy_below(
    src: &Path,
    dst: &Path,
    rel: &Path,
    skip: &dyn Fn(&Path) -> bool,
    unreadable: Unreadable,
) -> Result<()> {
    let meta = fs::symlink_metadata(src).with_context(|| format!("reading {}", src.display()))?;
    if !meta.is_dir() {
        bail!("{}: not a directory", src.display());
    }
    let entries = fs::read_dir(src).with_context(|| format!("listing {}", src.display()))?;
    fs::create_dir(dst).with_context(|| format!("creating {}", dst.display()))?;
    for entry in entries {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        if skip(&rel) {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_below(&from, &to, &rel, skip, unreadable)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(&from)?, &to)?;
            copy_times(&to, &entry.metadata()?)?;
        } else if kind.is_file() {
            let meta = entry.metadata()?;
            if unreadable == Unreadable::Skip && meta.permissions().mode() & 0o400 == 0 {
                continue;
            }
            copy_file(&from, &to, &meta).with_context(|| format!("copying {}", from.display()))?;
            copy_times(&to, &meta)?;
        } else {
            bail!("{}: not a file, symlink or directory", from.display());
        }
    }
    fs::set_permissions(dst, meta.permissions())?;
    copy_times(dst, &meta)
}

/// Copies file `from` (with metadata `meta`) to `to`, with its mode; one its
/// owner can't read with the owner's read bit set meanwhile.
fn copy_file(from: &Path, to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let mode = meta.permissions().mode();
    if mode & 0o400 != 0 {
        return fs::copy(from, to).map(drop);
    }
    fs::set_permissions(from, fs::Permissions::from_mode(mode | 0o400))?;
    let copied = fs::copy(from, to);
    fs::set_permissions(from, fs::Permissions::from_mode(mode))?;
    copied?;
    fs::set_permissions(to, fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gitfold-fsutil-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The file `replace` returns is the new one: appended to, `path` shows it.
    #[test]
    fn replace_returns_the_new_file() {
        let dir = scratch("replace");
        let path = dir.join("log");
        fs::write(&path, "old").unwrap();
        let (mut file, synced) = replace(&path, b"new").unwrap();
        synced.unwrap();
        io::Write::write_all(&mut file, b" more").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new more");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Writers replacing one file at once all succeed; it ends whole, one of
    /// theirs.
    #[test]
    fn concurrent_replaces() {
        let dir = scratch("concurrent");
        let path = dir.join("state");
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        write_atomic(&path, format!("writer {i}\n").repeat(100).as_bytes())
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let data = fs::read_to_string(&path).unwrap();
        let first = data.lines().next().unwrap();
        assert!(data.lines().all(|l| l == first) && data.lines().count() == 100);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Times before 1970 are kept, fractions of a second included.
    #[test]
    fn times_before_1970() {
        let dir = scratch("times");
        let file = dir.join("f");
        fs::write(&file, "x").unwrap();
        for t in [
            UNIX_EPOCH - Duration::new(86_400, 250_000_000),
            UNIX_EPOCH - Duration::from_secs(1),
            UNIX_EPOCH + Duration::new(1_700_000_000, 5),
        ] {
            set_times(&file, Some(t), Some(t)).unwrap();
            assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), t);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// A file its owner can't read: copied with its mode lifted meanwhile
    /// (`Lift`), or left out with the source untouched (`Skip`); either way
    /// the source ends as it was.
    #[test]
    fn unreadable_files() {
        let dir = scratch("unreadable");
        let src = dir.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("open"), "o").unwrap();
        fs::write(src.join("private"), "p").unwrap();
        fs::set_permissions(src.join("private"), fs::Permissions::from_mode(0o200)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        copy_tree(&src, &dir.join("lifted"), &|_| false, Unreadable::Lift).unwrap();
        assert_eq!(mode(&dir.join("lifted/private")), 0o200);
        fs::set_permissions(
            dir.join("lifted/private"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(dir.join("lifted/private")).unwrap(), "p");
        copy_tree(&src, &dir.join("skipped"), &|_| false, Unreadable::Skip).unwrap();
        assert!(dir.join("skipped/open").exists());
        assert!(!dir.join("skipped/private").exists());
        assert_eq!(mode(&src.join("private")), 0o200, "the source as it was");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A missing source is an error, not an empty copy.
    #[test]
    fn copy_of_nothing_fails() {
        let dir = scratch("missing");
        assert!(
            copy_tree(
                &dir.join("none"),
                &dir.join("dst"),
                &|_| false,
                Unreadable::Skip
            )
            .is_err()
        );
        assert!(!dir.join("dst").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
