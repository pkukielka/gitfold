//! Running the mount in the background: `gitfold mount` starts itself again with
//! `--foreground`, detached from the terminal (its own session, so closing the
//! terminal doesn't stop it; output to a log file), and returns once the mount
//! is up, or with the daemon's error. `gitfold unmount` stops it.

use std::fs::{self, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::daemon::control;
use crate::daemon::{self, serve};
use crate::prewarm::Prewarm;
use crate::refusal::Refusal;
use crate::{mount_table, prewarm, procs, settings};

/// How long `mount` waits for the daemon to mount.
const MOUNT_WAIT: Duration = Duration::from_secs(60);

/// Set for the daemon `gitfold mount` starts in the background: the mount
/// point and flags are recorded by that command, before it returns, not by
/// the daemon at an unknown moment after (see `mount`).
const RECORDED_BY_PARENT: &str = "GITFOLD_RECORDED_BY_MOUNT";

/// The default log file of a mount at `mountpoint`:
/// `$XDG_STATE_HOME/gitfold/<escaped mount point>.log`, by default under
/// `~/.local/state`.
fn default_log(mountpoint: &Path) -> Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
            Some(PathBuf::from(home).join(".local/state"))
        })
        .context("neither XDG_STATE_HOME nor HOME is set; pass --log")?;
    let name = crate::state::workspace_id(&mountpoint.display().to_string());
    Ok(state.join("gitfold").join(format!("{name}.log")))
}

/// The arguments of `gitfold mount`.
#[derive(clap::Args)]
pub struct MountArgs {
    /// The repository: its top-level work tree or its git directory.
    pub repo: PathBuf,
    pub mountpoint: PathBuf,
    /// Stay in the foreground, logging to stderr (for service managers).
    #[arg(long)]
    pub foreground: bool,
    /// Log file in the background (default:
    /// ~/.local/state/gitfold/<mount point>.log).
    #[arg(long)]
    pub log: Option<PathBuf>,
    /// FUSE worker threads (6 if unset or 0).
    #[arg(long)]
    pub threads: Option<usize>,
    /// Have the kernel send open/release for every file even with
    /// --no-share-inodes (slower; for benchmarks: bench/opens.sh). Shared
    /// inodes have them on anyway.
    #[arg(long, hide = true)]
    pub kernel_open: bool,
    /// Populate kernel caches in the background after a snapshot or workspace is opened.
    #[arg(long, value_enum, default_value = "meta")]
    pub prewarm: Prewarm,
    /// Prewarm threads per walk (default: 4, or half the CPUs if fewer).
    #[arg(long)]
    pub prewarm_threads: Option<usize>,
    /// Walks running at once; the others wait.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
    pub prewarm_walks: u64,
    /// Record the files Claude Code reads in workspaces, as its hook reports
    /// them, for `gitfold overlaps` (branches can say otherwise: `gitfold
    /// track-reads`).
    #[arg(long)]
    pub track_reads: bool,
    /// Give every workspace file its own inode. By default a file unchanged
    /// from the workspace's base shares one with the same file at the same
    /// path in other workspaces, and so the kernel's page cache; that needs
    /// the kernel to send an open and a release per file read, which this
    /// turns off too (one workspace reads faster, several use a page-cache
    /// copy each).
    #[arg(long)]
    pub no_share_inodes: bool,
}

impl MountArgs {
    /// The flags to record for mounting again the same way
    /// (`gitfold.mountOptions`): those mount takes the daemon's options from,
    /// the log file absolute; a flag added to `MountArgs` belongs here too.
    /// Not the hidden `--kernel-open`, for benchmarks only.
    fn flags(&self) -> Vec<String> {
        let mut flags = vec![
            format!("--prewarm={}", self.prewarm),
            format!("--prewarm-walks={}", self.prewarm_walks),
        ];
        flags.extend(self.threads.map(|n| format!("--threads={n}")));
        flags.extend(
            self.prewarm_threads
                .map(|n| format!("--prewarm-threads={n}")),
        );
        if self.track_reads {
            flags.push("--track-reads".into());
        }
        if self.no_share_inodes {
            flags.push("--no-share-inodes".into());
        }
        // Recorded one flag per line, as text: a log file path that can't be
        // isn't recorded (mounting again logs where it does by default).
        if let Some(log) = &self.log {
            let absolute = std::path::absolute(log).ok();
            match absolute.as_ref().and_then(|l| l.to_str()) {
                Some(text) if !text.contains('\n') => flags.push(format!("--log={text}")),
                _ => log::warn!(
                    "not recording the log file {} to mount again with: not a path in plain \
                     text",
                    log.display()
                ),
            }
        }
        flags
    }
}

/// Where the repository of `common_dir` is mounted: its mount, else mounted
/// again where it was last mounted (see `mount_again`); `None` if no mount
/// point is recorded (never mounted). Refused if the mount doesn't answer.
pub fn mount_or_again(common_dir: &Path) -> Result<Option<PathBuf>> {
    let mount = match mount_table::mount_of(common_dir)? {
        Some(mount) => mount,
        None => {
            let local = settings::Local::read(common_dir);
            match local.mountpoint() {
                Some(last) => mount_again(common_dir, &last, &local.mount_options())?,
                None => return Ok(None),
            }
        }
    };
    fs::metadata(&mount).with_context(|| {
        format!(
            "the gitfold mount at {} doesn't answer (its daemon gone?); `gitfold unmount` it",
            mount.display()
        )
    })?;
    Ok(Some(mount))
}

/// Mounts the repository of `common_dir` at `mountpoint` (where it last was:
/// `gitfold.mountpoint`, recorded by `gitfold mount`), with `flags`, those it
/// was last mounted with (`gitfold.mountOptions`): `gitfold mount` in the
/// background, its messages on stderr. The mount point, the repository's
/// mount found afterwards: another command may have mounted it meanwhile,
/// its mount refused.
fn mount_again(common_dir: &Path, mountpoint: &Path, flags: &[String]) -> Result<PathBuf> {
    // Gone with a reboot if it was on a tmpfs (/tmp, /run/user).
    fs::create_dir_all(mountpoint)
        .with_context(|| format!("creating mount point {}", mountpoint.display()))?;
    let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
    let status = Command::new(std::env::current_exe()?)
        .arg("mount")
        .args(flags)
        .arg("--")
        .arg(common_dir)
        .arg(mountpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stderr))
        .status()?;
    match mount_table::mount_of(common_dir)? {
        Some(mount) => Ok(mount),
        None => bail!(
            "{} isn't mounted, and mounting it at {} with {} failed ({status}); `gitfold \
             mount` it (that records its flags anew)",
            common_dir.display(),
            mountpoint.display(),
            match flags {
                [] => "the default flags (none recorded)".to_string(),
                _ => format!("the flags it last had ({})", flags.join(" ")),
            }
        ),
    }
}

/// `gitfold mount`: in the foreground, the daemon itself; else starts it in the
/// background (see `start`), records where and with which flags it is mounted
/// (`settings::set_mountpoint`; the daemon it starts doesn't: see
/// `RECORDED_BY_PARENT`) before returning, and says where it logs. Not
/// recorded, it fails, mounted all the same.
pub fn mount(args: MountArgs) -> Result<()> {
    let mountpoint = daemon::check(&args.mountpoint)?;
    if args.foreground {
        // Started by `gitfold mount` in the background: that one records.
        let flags = std::env::var_os(RECORDED_BY_PARENT)
            .is_none()
            .then(|| args.flags());
        // Not for what the daemon runs (git, hooks, a mount of another
        // repository among them).
        // SAFETY: no other thread yet: the daemon starts its own after.
        unsafe { std::env::remove_var(RECORDED_BY_PARENT) };
        return serve::run(serve::Options {
            repo: args.repo,
            mountpoint,
            threads: args.threads,
            kernel_open: args.kernel_open,
            prewarm: args.prewarm,
            prewarm_threads: args.prewarm_threads,
            prewarm_walks: args.prewarm_walks,
            track_reads: args.track_reads,
            share_inodes: !args.no_share_inodes,
            flags,
        });
    }
    let log = match &args.log {
        Some(log) => std::path::absolute(log)?,
        None => default_log(&mountpoint)?,
    };
    start(&mountpoint, &log)?;
    // Recorded before returning, once the mount answers: a caller (one
    // mounting it again) writes the config only after.
    let record = || -> Result<()> {
        let common_dir = crate::git::init(&std::path::absolute(&args.repo)?)?;
        settings::set_mountpoint(&common_dir, &mountpoint, &args.flags())
    };
    let recorded = record();
    outln!(
        "mounted at {} (log: {})",
        mountpoint.display(),
        log.display()
    )?;
    outln!("unmount with: gitfold unmount {}", mountpoint.display())?;
    // Mounted all the same, but not to be mounted again by itself.
    recorded.context(
        "the mount is up, but recording its mount point and flags in the git config failed: \
         commands that mount it again by themselves (`branch` with several --from, Claude \
         Code's worktree hook) won't, until `gitfold mount` records them",
    )
}

/// Runs this command again with `--foreground`, detached and logging to `log`,
/// and waits until `mountpoint` is mounted. The daemon resolves its arguments
/// in this process's working directory, then moves to `/`.
fn start(mountpoint: &Path, log: &Path) -> Result<()> {
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let ours_from = out.metadata()?.len() as usize;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(daemon_args(std::env::args_os().skip(1)))
        .env(RECORDED_BY_PARENT, "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    // A session of its own: no controlling terminal, so no SIGHUP when it closes.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("starting the daemon")?;
    let started = Instant::now();
    loop {
        if daemon::is_mounted(mountpoint) {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            // It failed: its error is the last thing it logged.
            let logged = fs::read(log).unwrap_or_default();
            let ours = String::from_utf8_lossy(logged.get(ours_from..).unwrap_or_default());
            let error = match ours.rfind("Error: ") {
                Some(at) => ours[at + "Error: ".len()..].trim(),
                None => ours.trim(),
            };
            if error.is_empty() {
                bail!("the daemon exited ({status}); see {}", log.display());
            }
            bail!("{error}");
        }
        if started.elapsed() > MOUNT_WAIT {
            // SIGTERM, not SIGKILL: a mount that comes up meanwhile is unmounted.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            bail!(
                "the mount didn't come up within {} s; see {}",
                MOUNT_WAIT.as_secs(),
                log.display()
            );
        }
        sleep(Duration::from_millis(20));
    }
}

/// `gitfold version`: this build's version and, for `mountpoint`, its
/// daemon's. Returns the exit code: 0 the same build, 3 another build
/// (remount to upgrade), 4 a daemon too old to tell, 5 no answer (busy).
pub fn version(mountpoint: Option<&Path>) -> Result<i32> {
    outln!("gitfold {}", crate::VERSION)?;
    let Some(mountpoint) = mountpoint else {
        return Ok(0);
    };
    let (mountpoint, _, common_dir) = gitfold_mount(mountpoint)?;
    let shown = mountpoint.display();
    let answer = control::request(&common_dir, &control::Request::Version, Some(WAIT));
    let (code, message) = match answer {
        Ok(Some(daemon)) => {
            outln!("daemon {daemon}")?;
            if daemon == crate::VERSION {
                return Ok(0);
            }
            (
                3,
                "runs another gitfold build: unmount and mount again to upgrade".to_string(),
            )
        }
        // No socket answering: the daemon gone (killed, crashed) leaves its
        // mount answering ENOTCONN; else it is starting, exiting or older
        // than the control socket.
        Ok(None) if daemon::is_stale(&mountpoint) => {
            bail!(
                "the daemon of {shown} is gone (killed?): `gitfold unmount {shown}`, then mount again"
            )
        }
        Ok(None) => (
            5,
            "doesn't answer (starting or exiting, or from before the control socket)".to_string(),
        ),
        // Requests are answered one at a time: a removal may be running.
        Err(e) if timed_out(&e) => {
            let wait = WAIT.as_secs();
            (
                5,
                format!("didn't answer within {wait} s (busy with a removal?)"),
            )
        }
        Err(e) if control::is_older_daemon(&e) => (4, format!("can't tell its version: {e:#}")),
        Err(e) => return Err(e.context(format!("asking the daemon of {shown}"))),
    };
    eprintln!("the daemon of {shown} {message}");
    Ok(code)
}

/// The gitfold mount at `mountpoint`: its canonical path, its source and its
/// repository's git common directory.
fn gitfold_mount(mountpoint: &Path) -> Result<(PathBuf, String, PathBuf)> {
    let mountpoint = daemon::canonical(mountpoint)?;
    let Some(source) = mount_table::gitfold_source(&mountpoint)? else {
        bail!("{} is not a gitfold mount", mountpoint.display());
    };
    let common_dir = mount_table::common_dir_of_source(&source);
    Ok((mountpoint, source, common_dir))
}

/// How long `version` and `unmount` wait for the daemon to answer.
const WAIT: Duration = Duration::from_secs(3);

/// `gitfold unmount`: unmounts, detaching the mount if it is busy, and waits
/// for the daemon to exit (after it brought workspace bases up to date), so
/// `remove` and `prune` can follow right away. A busy mount is waited for too
/// (say a `git maintenance run --auto` started by a commit), unless this
/// process or one it runs under (its shell, `make`, ...) is inside it: that
/// would wait forever, so it only detaches it and fails with `InUse`, the
/// daemon still running.
pub fn unmount(mountpoint: &Path) -> Result<()> {
    let (mountpoint, source, common_dir) = gitfold_mount(mountpoint)?;
    let shown = mountpoint.display();
    // Not one of the processes using it.
    std::env::set_current_dir("/")?;
    // Prewarm walkers keep the mount busy, which would make this only detach it.
    // The daemon stops them, and starts no more; killing them from here is for
    // daemons without the request (it would start queued ones meanwhile).
    // Briefly: a daemon that is stopped, hung or busy with a removal must not
    // keep it from unmounting.
    let stop = control::Request::StopPrewarm;
    let _ = control::request(&common_dir, &stop, Some(WAIT));
    prewarm::stop_below(&mountpoint);
    // If it doesn't go ahead, the mount stays: let the daemon walk again.
    let resume = |e: anyhow::Error| {
        let resume = control::Request::ResumePrewarm;
        let _ = control::request(&common_dir, &resume, Some(WAIT));
        e
    };
    let detached = !daemon::unmount(&mountpoint).map_err(resume)?;
    if detached {
        // Read while still mounted, so their paths still resolve.
        let users = procs::users(&mountpoint, &mountpoint);
        daemon::detach(&mountpoint).map_err(resume)?;
        let ours = procs::self_and_ancestors();
        if users.iter().any(|u| ours.contains(&u.pid)) {
            return Err(Refusal::InUse.error(format!(
                "{shown} is in use by this command or a process it runs under: detached it, \
                 but gitfold keeps running; it exits, and `gitfold remove` works, once the \
                 last process using it leaves (`cd` out)"
            )));
        }
        outln!("{shown} is in use: detached it; waiting for gitfold to exit once these leave:")?;
        for u in &users {
            outln!("  {u}")?;
        }
        if users.is_empty() {
            outln!("  (none visible here: in another mount namespace, a container or a sandbox?)")?;
        }
        outln!("Close them or `cd` out; Ctrl-C is safe: gitfold still exits once they leave.")?;
    }
    // The daemon holds the lock of its repository until it has exited.
    if !common_dir.is_dir() {
        outln!("unmounted {shown} (can't tell when gitfold exits: {source} not found)")?;
        return Ok(());
    }
    let started = Instant::now();
    // After detaching, the wait is for the processes listed.
    let mut told = if detached { 2 } else { 0 };
    while crate::lock::lock(&common_dir)?.is_none() {
        let waited = started.elapsed();
        if told == 0 && waited > Duration::from_secs(2) {
            outln!(
                "waiting for gitfold to exit (bringing workspace bases up to date, keeping the file sizes it learned)..."
            )?;
            told = 1;
        } else if told == 1 && waited > Duration::from_secs(15) {
            outln!(
                "still waiting: the repository is locked. The mount may still be in use in \
                 another mount namespace (a container, a sandbox), or a `gitfold remove`, \
                 `prune` or `branch --with-changes` holds the lock, or gitfold is still \
                 writing the file sizes it keeps (a large file, a slow disk). It is unmounted here; \
                 Ctrl-C is safe."
            )?;
            told = 2;
        }
        sleep(Duration::from_millis(50));
    }
    outln!("unmounted {shown}")?;
    Ok(())
}

/// Whether `e` is a read that timed out.
fn timed_out(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
}

/// The daemon's arguments, from `gitfold mount`'s: `--foreground` right after the
/// subcommand (so a `--` among the arguments can't turn it into a positional
/// one), and without `-C`, already applied: the daemon starts in this process's
/// directory.
fn daemon_args(args: impl Iterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut out = Vec::new();
    let (mut args, mut mount_seen) = (args.peekable(), false);
    while let Some(arg) = args.next() {
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(arg.as_os_str());
        match bytes {
            // Everything after it is positional.
            b"--" => {
                out.push(arg);
                out.extend(args);
                break;
            }
            b"-C" => {
                args.next();
            }
            _ if bytes.starts_with(b"-C") => {}
            b"mount" if !mount_seen => {
                mount_seen = true;
                out.push(arg);
                out.push("--foreground".into());
            }
            _ => out.push(arg),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::daemon_args;

    fn args(s: &str) -> Vec<String> {
        let input = s.split(' ').map(std::ffi::OsString::from);
        daemon_args(input)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    #[test]
    fn foreground_after_mount_without_c() {
        assert_eq!(args("mount r m"), ["mount", "--foreground", "r", "m"]);
        assert_eq!(args("-C x mount r m"), ["mount", "--foreground", "r", "m"]);
        assert_eq!(args("mount -C x r m"), ["mount", "--foreground", "r", "m"]);
        assert_eq!(
            args("-Cx mount --log l r m"),
            ["mount", "--foreground", "--log", "l", "r", "m"]
        );
        assert_eq!(
            args("mount -- -C mount"),
            ["mount", "--foreground", "--", "-C", "mount"]
        );
    }
}
