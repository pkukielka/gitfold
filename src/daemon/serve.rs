//! The daemon in the foreground (`gitfold mount --foreground`, which a
//! background mount runs too): mounting the repository with FUSE, answering
//! control requests, until unmounted.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use fuser::{Config, MountOption};

use super::control::{self, Request};
use super::{commit_graph, follow};
use crate::fs::{self, GitFold, NameChanges};
use crate::mount_table;
use crate::prewarm::{self, Prewarm};

/// Request threads by default, whatever the CPU count: they mostly load
/// small files, and large ones load on a thread per CPU (`fs::INLINE_BYTES`).
/// More contend on the kernel's request queue, one lock per mount: on 24
/// CPUs, 6 served a first `rg` over Chromium as fast as 24 (in a view too,
/// where every file loads on them), three at once 3% faster, three warm ones
/// about 10% faster, and a single warm one 4% slower (bench/RESULTS.md).
/// Stated in `gitfold mount --help` (`cli::mount`) and docs/reference.md.
const REQUEST_THREADS: usize = 6;

/// What `gitfold mount` says about the daemon (see its options there).
pub struct Options {
    pub repo: PathBuf,
    /// Checked (`daemon::check`).
    pub mountpoint: PathBuf,
    pub threads: Option<usize>,
    pub kernel_open: bool,
    pub prewarm: Prewarm,
    pub prewarm_threads: Option<usize>,
    pub prewarm_walks: u64,
    pub track_reads: bool,
    pub share_inodes: bool,
    /// The flags it was given, to record once mounted for mounting it again
    /// the same way (`cli::mount::mount_again`); none if `gitfold mount`
    /// started it, which records them itself.
    pub flags: Option<Vec<String>>,
}

/// Mounts `repo` at `mountpoint` and serves it until unmounted.
pub fn run(options: Options) -> Result<()> {
    let Options {
        repo,
        mountpoint,
        threads,
        kernel_open,
        prewarm,
        prewarm_threads,
        prewarm_walks,
        track_reads,
        share_inodes,
        flags,
    } = options;
    // Children (git, prewarm walkers) are waited for: an ignored SIGCHLD
    // inherited from whatever started the daemon would have the kernel reap
    // them first.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    prewarm::set_max_walks(prewarm_walks as usize);
    // Absolute: the repository handle keeps the path it was opened with.
    let common_dir = crate::git::init(&std::path::absolute(&repo)?)?;
    // Paths are resolved: don't keep the caller's directory busy (it may be
    // on another mount the user wants to unmount).
    std::env::set_current_dir("/")?;
    // Held until the daemon exits (see `crate::lock::mount_lock`).
    let _lock = crate::lock::mount_lock(&common_dir)?;
    // Before anything loads a tree (a request, the first round of `follow`).
    crate::git::sizes::collect(&common_dir);
    // Only now: while it waited for the lock, another daemon's mount may have
    // come up at this mount point, which a signal must not unmount.
    super::unmount_on_signal(mountpoint.clone());
    match crate::git::worktree::remove_old_snapshot_registrations(&common_dir) {
        Ok(0) => {}
        Ok(n) => log::info!("removed {n} snapshot registrations named as before 0.7"),
        Err(e) => log::warn!("removing snapshot registrations named as before 0.7: {e:#}"),
    }
    log::info!(
        "gitfold {}: mounting {} at {}",
        crate::VERSION,
        common_dir.display(),
        mountpoint.display()
    );
    let cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
    let mut config = Config::default();
    config.mount_options = vec![
        // Read-write: workspaces are writable; snapshots have no write bits, and
        // answer EROFS for what the kernel lets through.
        MountOption::DefaultPermissions,
        // The common dir, for people reading the mount table (`remove` detects
        // mounts by the lock).
        MountOption::FSName(mount_table::fs_name(&common_dir)),
        MountOption::Subtype("gitfold".into()),
    ];
    // 0 as unset: fuser serves with no fewer than one.
    let request_threads = threads.filter(|&n| n > 0).unwrap_or(REQUEST_THREADS);
    config.n_threads = Some(request_threads);
    config.clone_fd = true;
    let names = Arc::new(NameChanges::default());
    let fs = GitFold::new(
        common_dir.clone(),
        mountpoint.clone(),
        fs::Options {
            no_open: !kernel_open,
            prewarm,
            prewarm_threads: prewarm_threads.unwrap_or(prewarm::THREADS.min(cpus / 2).max(1)),
            track_reads,
            share_inodes,
        },
        names.clone(),
    );
    // Before mounting, so `remove` finds it once the mount is up. Without it
    // commands can't reach the daemon (`remove`, `branch -w`, `version`): not
    // mounted.
    let listener = control::bind(&common_dir)?;
    let removal = fs.removal();
    let workspaces = fs.workspaces();
    let following = fs.workspaces();
    let counter = super::counts::Counter::new(common_dir.clone(), fs.store(), fs.workspaces());
    let pauses = super::pauses::Pauses::new(common_dir.clone());
    let mounted = mountpoint.clone();
    let session = fuser::Session::new(fs, &mountpoint, &config)?;
    super::serving(&mountpoint);
    counter.mounted();
    let counts = Arc::clone(&counter);
    // Mounted: where and how commands mount it again (`cli::mount::mount_again`).
    if let Some(flags) = &flags
        && let Err(e) = crate::settings::set_mountpoint(&common_dir, &mountpoint, flags)
    {
        log::warn!("recording the mount point in the git config: {e:#}");
    }
    names.set_notifier(session.notifier());
    // After the notifier is set: a removal tells the kernel.
    control::serve(listener, move |request| match request {
        Request::Remove { name, force, check } => match check {
            true => removal.check(&name, force),
            false => {
                let removed = removal.remove(&name, force);
                // Whatever came of it: one that failed part way may have
                // deleted the workspace.
                counter.forget(&name);
                removed.inspect(|done| log::info!("{done}"))
            }
        },
        Request::Version => Ok(crate::VERSION.to_string()),
        Request::List => Ok(counter.list()? + &pauses.report()),
        Request::ResumePrewarm => {
            prewarm::resume();
            log::info!("prewarm resumed: the unmount didn't go ahead");
            Ok("prewarm resumed".into())
        }
        Request::Prewarm { branch } => Ok(workspaces.prewarm_now(&branch)),
        Request::TrackReads { branch } => workspaces.track_reads_now(&branch),
        Request::RecordReads { paths } => Ok(workspaces.record_reads(paths)),
        Request::Fork { from, to } => workspaces
            .fork(&from, &to)
            .inspect(|done| log::info!("{done}")),
        Request::StopPrewarm => {
            prewarm::stop_for_unmount(mounted.clone());
            log::info!("prewarm stopped for the unmount");
            Ok("prewarm stopped for the unmount".into())
        }
    })?;
    // Once mounted: a move runs git through the mount.
    follow::spawn(common_dir.clone(), following);
    commit_graph::spawn(common_dir.clone());
    super::sizes::spawn();
    if let Some(name) = crate::fs::test_hang()
        && std::env::var_os("GITFOLD_TEST_HANG_SELF").is_some()
    {
        // For tests: a request of the daemon's own that is never answered
        // (see `fs::test_hang`), as one stuck at exit would be: `exit` must
        // still end the process.
        let path = mountpoint.join(name);
        std::thread::spawn(move || std::fs::metadata(path));
    }
    let served = session.run();
    // Ended by `exit` (a second signal): it exits now, with its own code,
    // cutting short what is left here.
    super::exiting();
    match served {
        // Unmounted: nothing changes the workspaces from here on.
        Ok(()) => {
            counts.leave();
            super::sizes::leave();
        }
        // The connection may still be there: aborted before exiting.
        Err(_) => super::abort(),
    }
    Ok(served?)
}
