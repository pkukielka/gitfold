//! The daemon's control socket: how commands ask a running daemon to do what
//! they would do themselves unmounted (`remove`, `branch --with-changes`), to
//! apply a setting to an open workspace (`prewarm`, `track-reads`), to stop
//! prewarm walks before an unmount (and resume them if it fails), or to tell
//! its version.
//!
//! A Unix socket at `.git/gitfold/.control`, so the repository's permissions
//! guard it (an abstract socket name could be taken by any local user), and
//! only the daemon holding the repository lock binds it (replacing one left by
//! a crash). It is reached as `/proc/self/fd/<dir>/.control`: socket paths are
//! limited to 107 bytes. The daemon only answers processes of its own user.
//! One request per connection: the client writes it and shuts its side down;
//! the daemon answers `ok` or `error`, a newline, then the message (for a
//! refusal, then `refusal: <kind>` on a last line; `incomplete`, the one kind
//! that isn't a refusal, for an `error` whose message says what was done).

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use crate::refusal::Refusal;
use anyhow::{Context, Result, bail};
use log::{debug, warn};

/// The daemon answered that it doesn't know the request.
#[derive(Debug)]
struct OlderDaemon;

impl std::fmt::Display for OlderDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(
            "the gitfold daemon doesn't know this request: it runs an older gitfold (remount \
             to upgrade it)",
        )
    }
}

impl std::error::Error for OlderDaemon {}

/// Whether `e` says the daemon runs an older gitfold (see `OlderDaemon`).
pub fn is_older_daemon(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<OlderDaemon>().is_some())
}

/// The answer to a request the daemon doesn't know.
const UNKNOWN: &str = "unknown request";

/// Precedes the kind of a refusal at the end of an `error` answer.
const REFUSAL: &str = "\nrefusal: ";

/// How long the daemon waits for a client to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How many requests wait their turn at most (each holds a connection, so a
/// descriptor): the next is told the daemon is busy.
const QUEUED: usize = 256;

/// How many requests are read, or answered on threads of their own, at
/// once at most: the next is told the daemon is busy.
const THREADS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Remove workspace `name`, or snapshot `@<rev>`.
    Remove {
        name: String,
        force: bool,
        /// Only check what would be refused.
        check: bool,
    },
    /// Stop prewarm walks, running and queued, and start no more: an unmount
    /// follows.
    StopPrewarm,
    /// Start walks again: the unmount after `StopPrewarm` failed.
    ResumePrewarm,
    /// Walk the workspace of `branch` now in its mode (just set), if it is
    /// open; stop walking it if that is `none`.
    Prewarm { branch: String },
    /// Record reads in the workspace of `branch` or stop, as its setting (just
    /// set) says, if it is open.
    TrackReads { branch: String },
    /// Create branch `to` at `from`'s tip with `from`'s uncommitted changes.
    Fork { from: String, to: String },
    /// Which gitfold build the daemon runs (`crate::VERSION`).
    Version,
    /// Record that the files at `paths` (relative to the mount point) were
    /// read, in the open, tracked workspaces they are in, as Claude Code's
    /// hook reports them.
    RecordReads { paths: Vec<String> },
    /// What the daemon has of every workspace for `gitfold list`
    /// (`daemon::counts`). It replaced `counts`: an older `gitfold list` is
    /// refused, and shows no counts.
    List,
}

impl Request {
    /// Whether it is answered on a thread of its own: one that may take
    /// long (copying or reading a workspace's changes), and one that must not
    /// wait behind another (`gitfold list`, behind a removal).
    fn own_thread(&self) -> bool {
        matches!(self, Request::Fork { .. } | Request::List)
    }

    fn encode(&self) -> Vec<u8> {
        match self {
            // `check` as another verb: daemons that don't know it refuse it.
            Request::Remove { name, force, check } => {
                let verb = if *check { "check-remove" } else { "remove" };
                format!("{verb}\n{}\n{name}\n", *force as u8)
            }
            Request::StopPrewarm => "stop-prewarm\n".to_string(),
            Request::ResumePrewarm => "resume-prewarm\n".to_string(),
            Request::Prewarm { branch } => format!("prewarm\n{branch}\n"),
            Request::TrackReads { branch } => format!("track-reads\n{branch}\n"),
            Request::Fork { from, to } => format!("fork\n{from}\n{to}\n"),
            Request::Version => "version\n".to_string(),
            Request::List => "list\n".to_string(),
            // NUL-separated: a path may hold a newline.
            Request::RecordReads { paths } => format!("record-reads\n{}", paths.join("\0")),
        }
        .into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Request> {
        let text = std::str::from_utf8(bytes).context("request not UTF-8")?;
        if let Some(paths) = text.strip_prefix("record-reads\n") {
            let paths = paths.split('\0').filter(|p| !p.is_empty());
            return Ok(Request::RecordReads {
                paths: paths.map(String::from).collect(),
            });
        }
        match text.split('\n').collect::<Vec<_>>()[..] {
            [verb @ ("remove" | "check-remove"), force, name, ""] => Ok(Request::Remove {
                name: name.to_string(),
                force: force == "1",
                check: verb == "check-remove",
            }),
            ["stop-prewarm", ""] => Ok(Request::StopPrewarm),
            ["resume-prewarm", ""] => Ok(Request::ResumePrewarm),
            ["prewarm", branch, ""] => Ok(Request::Prewarm {
                branch: branch.to_string(),
            }),
            ["track-reads", branch, ""] => Ok(Request::TrackReads {
                branch: branch.to_string(),
            }),
            ["fork", from, to, ""] => Ok(Request::Fork {
                from: from.to_string(),
                to: to.to_string(),
            }),
            ["version", ""] => Ok(Request::Version),
            ["list", ""] => Ok(Request::List),
            _ => bail!(UNKNOWN),
        }
    }
}

/// Runs `f` with a short path to the control socket of the repository with git
/// common directory `common_dir` (valid while `f` runs).
fn with_path<T>(
    common_dir: &Path,
    f: impl FnOnce(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let dir = File::open(crate::state::state_root(common_dir))?;
    f(&PathBuf::from(format!(
        "/proc/self/fd/{}/.control",
        dir.as_raw_fd()
    )))
}

/// Sends `request` to the daemon of `common_dir`: `Ok(None)` if no daemon
/// listens, else its answer, or its refusal as the error. Waits at most
/// `timeout` for the answer, if given (requests are answered one at a time,
/// but for those on threads of their own: see `Request::own_thread`).
pub fn request(
    common_dir: &Path,
    request: &Request,
    timeout: Option<Duration>,
) -> Result<Option<String>> {
    let mut stream = match with_path(common_dir, |path| UnixStream::connect(path)) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
            return Ok(None);
        }
        Err(e) => return Err(e).context("connecting to the gitfold daemon"),
    };
    stream.set_read_timeout(timeout)?;
    stream.write_all(&request.encode())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .context("reading the gitfold daemon's answer")?;
    match answer.split_once('\n') {
        Some(("ok", message)) => Ok(Some(message.to_string())),
        Some(("error", message)) => {
            // A refusal's kind is on the last line (see `serve`).
            let kind = message.rsplit_once(REFUSAL).and_then(|(text, name)| {
                let refusal = Refusal::ALL.into_iter().find(|r| r.name() == name)?;
                Some((text, refusal))
            });
            match kind {
                Some((text, refusal)) => Err(refusal.error(text)),
                None if message == UNKNOWN => Err(anyhow::Error::new(OlderDaemon)),
                None => bail!("{message}"),
            }
        }
        _ => bail!("the gitfold daemon gave no answer (see its log)"),
    }
}

/// Creates the control socket of `common_dir`. The caller holds the
/// repository lock: a socket left there is stale.
pub fn bind(common_dir: &Path) -> Result<UnixListener> {
    fs::create_dir_all(crate::state::state_root(common_dir))?;
    let listener = with_path(common_dir, |path| {
        if let Err(e) = fs::remove_file(path)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e);
        }
        UnixListener::bind(path)
    });
    listener.context("creating the control socket")
}

/// Answers requests on `listener` with `handle`: one at a time, but for
/// those answered on threads of their own (`Request::own_thread`).
pub fn serve(
    listener: UnixListener,
    handle: impl Fn(Request) -> Result<String> + Send + Sync + 'static,
) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    let handle = Arc::new(handle);
    // The other requests, answered in turn on one thread, so `list` never
    // waits behind a removal.
    // Each waiting holds its connection open, so only so many wait.
    let (in_turn, queued) = std::sync::mpsc::sync_channel::<(UnixStream, Request)>(QUEUED);
    let worker = handle.clone();
    thread::Builder::new()
        .name("control queue".into())
        .spawn(move || {
            for (mut stream, request) in queued {
                // A panic answering one (a bug) leaves the next their answers.
                let answer = || worker(request);
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(answer));
                let answer = answer.unwrap_or_else(|_| {
                    warn!("control socket: answering a request panicked (see above)");
                    Err(anyhow::anyhow!("the gitfold daemon failed (see its log)"))
                });
                reply(&mut stream, answer);
            }
        })?;
    thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            // The loop only accepts: each request is read on a thread of its
            // own, so a client slow to send holds up no other.
            let reading = Arc::new(AtomicUsize::new(0));
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    // Out of file descriptors, say: don't spin.
                    thread::sleep(Duration::from_millis(100));
                    continue;
                };
                if peer_uid(&stream) != Some(uid) {
                    warn!("control socket: refused a connection from another user");
                    continue;
                }
                if reading.fetch_add(1, Ordering::Relaxed) >= THREADS {
                    reading.fetch_sub(1, Ordering::Relaxed);
                    reply(&mut stream, Err(busy()));
                    continue;
                }
                let (handle, in_turn, reading) = (handle.clone(), in_turn.clone(), reading.clone());
                let spawned =
                    thread::Builder::new()
                        .name("control request".into())
                        .spawn(move || {
                            // Counted down however it ends (a panic answering
                            // is a bug, logged where it happened).
                            let answer = || answer(stream, &*handle, &in_turn);
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(answer));
                            reading.fetch_sub(1, Ordering::Relaxed);
                        });
                if let Err(e) = spawned {
                    warn!("control socket: no thread for a request: {e}");
                }
            }
        })?;
    Ok(())
}

/// Reads the request on `stream` and answers it with `handle`: here, if it
/// is answered on a thread of its own (`Request::own_thread`: this one, so
/// the requests that must not wait don't wait behind it), else in its turn
/// (`in_turn`).
fn answer(
    mut stream: UnixStream,
    handle: &(impl Fn(Request) -> Result<String> + ?Sized),
    in_turn: &SyncSender<(UnixStream, Request)>,
) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut bytes = Vec::new();
    let request = match stream.read_to_end(&mut bytes) {
        Ok(_) => Request::decode(&bytes),
        Err(e) => Err(e.into()),
    };
    match request {
        Ok(request) if request.own_thread() => reply(&mut stream, handle(request)),
        Ok(request) => match in_turn.try_send((stream, request)) {
            Ok(()) => {}
            Err(TrySendError::Full((mut stream, _))) => reply(&mut stream, Err(busy())),
            // No thread to answer: none given, as the client says.
            Err(TrySendError::Disconnected(_)) => {}
        },
        Err(e) => reply(&mut stream, Err(e)),
    }
}

/// What a request the daemon has no room for is told: to try again
/// (`remove --wait` does).
fn busy() -> anyhow::Error {
    Refusal::InUse.error("the gitfold daemon is busy (a removal under way?): try again")
}

/// The user id of the process at the other end of `stream`.
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(cred.uid)
}

/// Sends `answer` to the client on `stream`: `ok` or `error`, a newline, the message.
fn reply(stream: &mut UnixStream, answer: Result<String>) {
    let reply = match answer {
        Ok(message) => {
            debug!("control: {message}");
            format!("ok\n{message}")
        }
        // The kind of a refusal on a line of its own, last, so the message stays
        // readable for clients that don't know it.
        Err(e) => match Refusal::of(&e) {
            Some(refusal) => format!("error\n{e:#}{REFUSAL}{}", refusal.name()),
            None => format!("error\n{e:#}"),
        },
    };
    // The client may have gone (Ctrl-C); nothing to do then.
    let _ = stream.write_all(reply.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every request reads back as sent: the wire format daemons and clients of
    /// different builds share.
    #[test]
    fn requests_round_trip() {
        let names = ["ws", "agent/task 17", "100%/x", "@origin/main~2"];
        let mut requests = vec![
            Request::StopPrewarm,
            Request::ResumePrewarm,
            Request::Version,
            Request::List,
            Request::RecordReads { paths: vec![] },
        ];
        for n in names {
            for (force, check) in [(false, false), (true, false), (false, true), (true, true)] {
                requests.push(Request::Remove {
                    name: n.to_string(),
                    force,
                    check,
                });
            }
            requests.push(Request::Prewarm {
                branch: n.to_string(),
            });
            requests.push(Request::TrackReads {
                branch: n.to_string(),
            });
            requests.push(Request::Fork {
                from: n.to_string(),
                to: format!("{n}-2"),
            });
            requests.push(Request::RecordReads {
                paths: vec![format!("{n}/a.txt"), "d/new\nline".into(), "zażółć".into()],
            });
        }
        for r in requests {
            assert_eq!(Request::decode(&r.encode()).unwrap(), r);
        }
    }

    /// A verb this build doesn't know (a newer client's) is refused as such.
    #[test]
    fn unknown_requests() {
        for bytes in [&b"freeze\nws\n"[..], b"remove\n1\nws", b"", b"\xff"] {
            assert!(Request::decode(bytes).is_err(), "{bytes:?}");
        }
        let e = Request::decode(b"freeze\nws\n").unwrap_err();
        assert_eq!(e.to_string(), UNKNOWN);
    }
}
