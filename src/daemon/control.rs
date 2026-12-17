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

use parking_lot::Mutex;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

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

/// How many requests are being read on threads of their own at once at
/// most (each for as long as its client takes to send it): the next is read
/// by the loop itself.
const READING: usize = 64;

/// The longest request read (`record-reads` names many paths; none comes
/// near).
const MAX_REQUEST: usize = 64 << 20;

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
    /// What the daemon has for `gitfold list`: of every workspace
    /// (`daemon::counts`), then of the branches that follow a parent
    /// (`daemon::pauses`). It replaced `counts`: an older `gitfold list` is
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
                reply(&mut stream, guarded(&*worker, request));
            }
        })?;
    thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            // The loop only accepts: each request is read on a thread of its
            // own, so a client slow to send holds up no other. With
            // `READING` being read, or no thread to be had, it reads one
            // itself, as it did them all once.
            let reading = Arc::new(AtomicUsize::new(0));
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    // Out of file descriptors, say: don't spin.
                    thread::sleep(Duration::from_millis(100));
                    continue;
                };
                if peer_uid(&stream) != Some(uid) {
                    warn!("control socket: refused a connection from another user");
                    continue;
                }
                let Some(slot) = Slot::take(&reading) else {
                    answer(stream, None, &handle, &in_turn);
                    continue;
                };
                // Taken by the thread, or back here if there is none.
                let client = Arc::new(Mutex::new(Some((stream, slot))));
                let (theirs, handle_, in_turn_) = (client.clone(), handle.clone(), in_turn.clone());
                let spawned =
                    thread::Builder::new()
                        .name("control request".into())
                        .spawn(move || {
                            if let Some((stream, slot)) = theirs.lock().take() {
                                answer(stream, Some(slot), &handle_, &in_turn_);
                            }
                        });
                if let Err(e) = spawned {
                    warn!("control socket: no thread for a request: {e}");
                    if let Some((stream, _)) = client.lock().take() {
                        answer(stream, None, &handle, &in_turn);
                    }
                }
            }
        })?;
    Ok(())
}

/// One of the `READING` requests read on threads of their own at once,
/// until dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(reading: &Arc<AtomicUsize>) -> Option<Slot> {
        let slot = Slot(reading.clone());
        // Counted first: dropped, it counts down again.
        (reading.fetch_add(1, Ordering::Relaxed) < READING).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Reads the request on `stream` (holding `slot` meanwhile) and answers it
/// with `handle`: here, if it is answered on a thread of its own
/// (`Request::own_thread`) and this is one (`slot` given), so the requests
/// that must not wait don't wait behind it; else in its turn (`in_turn`).
fn answer(
    mut stream: UnixStream,
    slot: Option<Slot>,
    handle: &Arc<impl Fn(Request) -> Result<String> + Send + Sync + 'static>,
    in_turn: &SyncSender<(UnixStream, Request)>,
) {
    let on_own = slot.is_some();
    let request = read(&mut stream).and_then(|bytes| Request::decode(&bytes));
    drop(slot);
    match request {
        Ok(request) if request.own_thread() && on_own => {
            reply(&mut stream, guarded(&**handle, request))
        }
        Ok(request) if request.own_thread() => {
            // Back here if there is no thread for it.
            let stream = Arc::new(Mutex::new(Some(stream)));
            let (theirs, handle) = (stream.clone(), handle.clone());
            let spawned = thread::Builder::new()
                .name("control request".into())
                .spawn(move || {
                    if let Some(mut stream) = theirs.lock().take() {
                        reply(&mut stream, guarded(&*handle, request));
                    }
                });
            if let Err(e) = spawned {
                warn!("control socket: no thread for a request: {e}");
                if let Some(mut stream) = stream.lock().take() {
                    reply(&mut stream, Err(busy()));
                }
            }
        }
        Ok(request) => match in_turn.try_send((stream, request)) {
            Ok(()) => {}
            Err(TrySendError::Full((mut stream, _))) => reply(&mut stream, Err(busy())),
            // No thread to answer: none given, as the client says.
            Err(TrySendError::Disconnected(_)) => {}
        },
        Err(e) => reply(&mut stream, Err(e)),
    }
}

/// The request a client sends on `stream`, all of it: given `READ_TIMEOUT`
/// in all, and `MAX_REQUEST` bytes.
fn read(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let until = Instant::now() + READ_TIMEOUT;
    let (mut bytes, mut chunk) = (Vec::new(), [0; 8192]);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("the request wasn't sent within {READ_TIMEOUT:?}");
        }
        if bytes.len() > MAX_REQUEST {
            // Its client, still sending, may see only a closed connection.
            warn!("control socket: a request over {MAX_REQUEST} bytes refused");
            bail!("the request is too long");
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            // Out of time: said above.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The answer of `handle` to `request`; if it panics (a bug), that the
/// daemon failed: the client is told, and the next requests are answered.
fn guarded(handle: &impl Fn(Request) -> Result<String>, request: Request) -> Result<String> {
    let answer = std::panic::AssertUnwindSafe(|| handle(request));
    std::panic::catch_unwind(answer).unwrap_or_else(|_| {
        warn!("control socket: answering a request panicked (see above)");
        Err(anyhow::anyhow!("the gitfold daemon failed (see its log)"))
    })
}

/// What a request the daemon has no room for is told: to try again
/// (`remove --wait` does).
fn busy() -> anyhow::Error {
    Refusal::InUse.error("the gitfold daemon is busy: try again")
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
