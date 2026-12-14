//! Threads, thread pools and processes the program starts, on every CPU it
//! may use.
//!
//! A thread or process inherits the CPU set of the thread that starts it.
//! Over io_uring (`gitfold mount --io-uring`) each request thread is pinned to
//! the CPU whose requests it serves, so a thread or git process started while
//! serving a request would otherwise run on that one CPU only, however many
//! there are. Everything started through here gets the CPU set the program
//! started with instead. `clippy.toml` refuses the std and rayon calls this
//! wraps anywhere else. Threads that dependencies start on their own (gix's
//! parallel index decoding, say) aren't covered: none do while serving a
//! request.

#![allow(clippy::disallowed_methods)]

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::OnceLock;
use std::thread::{Builder, JoinHandle, Scope, ScopedJoinHandle};

use nix::sched::{CpuSet, sched_getaffinity, sched_setaffinity};
use nix::unistd::Pid;

/// The CPU set the program started with (`init`).
static CPUS: OnceLock<CpuSet> = OnceLock::new();

/// The calling thread's CPU set.
fn current() -> Option<CpuSet> {
    sched_getaffinity(Pid::from_raw(0)).ok()
}

/// Records the CPU set to give what is started: first thing in `main`,
/// before any thread could be pinned.
pub fn init() {
    match current() {
        Some(set) => _ = CPUS.set(set),
        None => log::warn!("can't read the CPU set: what pinned threads start stays on their CPU"),
    }
}

/// Gives the calling thread the program's CPU set (none recorded: leaves it).
/// Only a system call: safe between fork and exec.
fn restore() {
    if let Some(set) = CPUS.get() {
        let _ = sched_setaffinity(Pid::from_raw(0), set);
    }
}

/// `std::thread::Builder::new().name(name).spawn(f)`, on every CPU.
pub fn thread<F, T>(name: impl Into<String>, f: F) -> io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    Builder::new().name(name.into()).spawn(move || {
        restore();
        f()
    })
}

/// `Builder::new().name(name).spawn_scoped(scope, f)`, on every CPU.
pub fn scoped<'scope, 'env, F, T>(
    scope: &'scope Scope<'scope, 'env>,
    name: impl Into<String>,
    f: F,
) -> io::Result<ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    Builder::new()
        .name(name.into())
        .spawn_scoped(scope, move || {
            restore();
            f()
        })
}

/// `Command::new(program)`, the process on every CPU. Only from a thread
/// with another CPU set (a pinned request thread) does the child reset its
/// own: std starts a command with a `pre_exec` by fork, not posix_spawn,
/// which costs milliseconds in a process this size.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    if let Some(&set) = CPUS.get()
        && current() != Some(set)
    {
        // SAFETY: only a system call, which is safe between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let _ = sched_setaffinity(Pid::from_raw(0), &set);
                Ok(())
            })
        };
    }
    command
}

/// `rayon::ThreadPoolBuilder::new()`, its threads on every CPU.
pub fn pool() -> rayon::ThreadPoolBuilder {
    rayon::ThreadPoolBuilder::new().start_handler(|_| restore())
}

/// Builds rayon's global pool through `pool`. Otherwise the first thread to
/// use it builds it, without `pool`'s handler: a pinned request thread (a
/// tree load) would pin it. Already built (by an earlier use): left as is.
pub fn global_pool() {
    let _ = pool().build_global();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpus(set: CpuSet) -> usize {
        (0..CpuSet::count())
            .filter(|&cpu| set.is_set(cpu).unwrap_or(false))
            .count()
    }

    fn cpus_of_this_thread() -> usize {
        cpus(current().unwrap())
    }

    /// Pins the calling thread to the CPU it runs on.
    fn pin() {
        let mut one = CpuSet::new();
        // SAFETY: a plain system call.
        one.set(unsafe { libc::sched_getcpu() } as usize).unwrap();
        sched_setaffinity(Pid::from_raw(0), &one).unwrap();
    }

    /// From a pinned thread, threads, pools and processes started here get
    /// the program's CPU set back.
    #[test]
    fn started_from_a_pinned_thread_run_on_every_cpu() {
        init();
        let all = cpus_of_this_thread();
        let from_pinned = thread("pinned", move || {
            pin();
            assert_eq!(cpus_of_this_thread(), 1);
            let threaded = thread("child", cpus_of_this_thread)
                .unwrap()
                .join()
                .unwrap();
            let scoped = std::thread::scope(|s| {
                scoped(s, "scoped", cpus_of_this_thread)
                    .unwrap()
                    .join()
                    .unwrap()
            });
            let pooled = pool()
                .num_threads(1)
                .build()
                .unwrap()
                .install(cpus_of_this_thread);
            let out = command("sh")
                .args(["-c", "grep Cpus_allowed_list /proc/self/status"])
                .output()
                .unwrap();
            (
                threaded,
                scoped,
                pooled,
                String::from_utf8(out.stdout).unwrap(),
            )
        });
        let (threaded, scoped, pooled, process) = from_pinned.unwrap().join().unwrap();
        assert_eq!((threaded, scoped, pooled), (all, all, all));
        // The process's list is the program's, not the pinned thread's one CPU.
        let ours = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = ours
            .lines()
            .find(|l| l.starts_with("Cpus_allowed_list"))
            .unwrap();
        assert_eq!(process.trim(), line.trim());
    }
}
