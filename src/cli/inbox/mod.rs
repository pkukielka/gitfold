//! Messages and watching, on the task folders (`state::task`):
//! `gitfold watch`, `gitfold inbox` and `gitfold send`.
//!
//! An inbox is a directory of a task folder (`gitfold.inbox`, see `settings::Local::inbox`) holding one
//! file per message, named `<nanoseconds>-<from id>` so that names sort by
//! arrival. A message is header lines (`from:`, `time:`, optionally
//! `subject:`), an empty line, then the body. Senders write a dot-named file
//! and link it into place; readers take a message by renaming it to
//! `.taken-<pid>-<name>`, so each goes to one reader, and delete it once it is
//! printed (one a dead reader left is put back). Dot names are never messages.
//! Everything is plain files: anything can send or read, and watchers use
//! inotify on the real directory, mounted or not.

mod message;
mod watch;

pub use watch::{WatchArgs, watch};

use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use crate::git;
use crate::inotify::{self, Inotify};
use crate::settings;
use crate::state::task::TaskDir;
use crate::state::workspace_id;
pub(crate) use message::json_str;
use message::{Message, messages, rfc3339, take};

/// How often a rewake waiter checks that the session that started it is
/// still there.
const PARENT_CHECK: Duration = Duration::from_secs(5);

/// The inbox of `branch`, which must exist as a branch.
fn inbox_dir(common_dir: &Path, branch: &str) -> Result<PathBuf> {
    git::require_branch(branch)?;
    let local = settings::Local::read(common_dir);
    Ok(TaskDir::with(&local, common_dir, branch)
        .dir
        .join(local.inbox()))
}

/// The exit code of a wait that timed out (`--timeout`), as GNU `timeout`'s.
const TIMED_OUT: i32 = 124;

/// `now + secs`, or `None` (no deadline) if that overflows or no time is given.
fn deadline(secs: Option<u64>) -> Option<Instant> {
    secs.and_then(|s| Instant::now().checked_add(Duration::from_secs(s)))
}

/// The time left until `deadline`, if there is one.
fn remaining(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()))
}

/// How `gitfold inbox` hands messages to a Claude Code hook (`--claude-hook`).
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Hook {
    /// `UserPromptSubmit`: the messages on stdout, which becomes context.
    UserPromptSubmit,
    /// `PostToolUse`: the messages as `additionalContext`, in the hook's JSON;
    /// nothing for a subagent's tool calls (its context isn't the session's).
    /// It also marks the agent present in its workspace (`state::agents`).
    PostToolUse,
    /// An `asyncRewake` hook (on `Stop`): waits for a message, then puts it on
    /// stderr and exits 2, which wakes an idle session. One such waiter per
    /// inbox; others exit at once. It ends with the session.
    Rewake,
}

/// `gitfold inbox`: takes the messages in a workspace's inbox and prints them
/// (see `take_all`). Returns the exit code. As a Claude Code hook, which runs
/// in every session, it does nothing outside a workspace; inside one, an
/// error exits 1 (`hook::failed`), nothing handed over.
pub fn inbox(args: InboxArgs) -> Result<i32> {
    let hook = args.claude_hook.is_some();
    if args.claude_hook == Some(Hook::PostToolUse) {
        let input = super::hook::input();
        // Failing, nothing is taken: the messages wait for the next call.
        if let Err(e) = super::claude::tool_used(&input) {
            return Ok(super::hook::failed("gitfold inbox", e));
        }
        // A subagent's context isn't the session's.
        if super::hook::field(&input, "agent_id").is_some() {
            return Ok(0);
        }
    }
    // A hook only ever takes a workspace's messages: git finds its repository
    // (no looking through the mount table on every tool use).
    let repo = if hook {
        crate::git::discover(Path::new("."))
    } else {
        super::repo()
    };
    let found = repo.and_then(|repo| {
        let branch = super::branch_or_current(args.branch.clone(), &repo)?;
        Ok((repo, branch))
    });
    let (repo, branch) = match found {
        Ok(found) => found,
        Err(_) if hook => return Ok(0),
        Err(e) => return Err(e),
    };
    match take_all(&repo, &branch, &args) {
        Err(e) if hook => Ok(super::hook::failed("gitfold inbox", e)),
        result => result,
    }
}

/// Takes the messages in the inbox of `branch` and prints them (each as
/// written, an empty line between; or one JSON object per line). With `wait`,
/// if there are none, waits for one (up to `timeout`, if given: then exits
/// `TIMED_OUT`, printing nothing). With `peek`,
/// only lists them, taking nothing: `from` and `subject` (or the body's first
/// line), one per line; nothing when empty. With `claude_hook`, hands them to
/// a Claude Code hook instead. Returns the exit code.
fn take_all(repo: &Path, branch: &str, args: &InboxArgs) -> Result<i32> {
    let common_dir = git::init(repo)?;
    let dir = inbox_dir(&common_dir, branch)?;
    if args.peek {
        for path in messages(&dir)? {
            let Ok(bytes) = fs::read(&path) else {
                continue; // taken meanwhile
            };
            let m = Message::parse(&path, &String::from_utf8_lossy(&bytes));
            match args.json {
                true => outln!("{}", m.json())?,
                false => {
                    let about = match m.header("subject") {
                        "" => m.body.lines().next().unwrap_or(""),
                        subject => subject,
                    };
                    outln!("{}\t{about}", m.header("from"))?;
                }
            }
        }
        return Ok(0);
    }
    let rewake = args.claude_hook == Some(Hook::Rewake);
    let wait = args.wait || rewake;
    // One rewake waiter per inbox: each `Stop` starts one.
    let _lock = match rewake {
        true => match lock(&dir)? {
            Some(lock) => Some(lock),
            None => return Ok(0),
        },
        false => None,
    };
    let parent = unsafe { libc::getppid() };
    let deadline = deadline(args.timeout);
    // Watching before looking: a message arriving in between isn't missed.
    let mut watch = None;
    let taken = loop {
        if wait && watch.is_none() {
            fs::create_dir_all(&dir)?;
            watch = Some(Inotify::watch(
                &dir,
                libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
            )?);
        }
        let mut taken = Vec::new();
        for path in messages(&dir)? {
            if let Some(found) = take(&path)? {
                taken.push(found);
            }
        }
        let Some(w) = &watch else { break taken };
        if !taken.is_empty() {
            break taken;
        }
        // In chunks for a rewake waiter, to notice its session is gone.
        let limit = match (remaining(deadline), rewake) {
            (Some(left), true) => Some(left.min(PARENT_CHECK)),
            (None, true) => Some(PARENT_CHECK),
            (left, false) => left,
        };
        let events = w.read(limit)?;
        if events.iter().any(|(mask, _)| mask & inotify::LOST != 0) {
            watch = None; // made again, then everything listed
        }
        let timed_out = deadline.is_some_and(|d| Instant::now() >= d);
        let orphaned = rewake && unsafe { libc::getppid() } != parent;
        if events.is_empty() && (timed_out || orphaned) {
            break taken;
        }
    };
    let text: String = match args.json {
        true => taken.iter().map(|(m, _)| m.json() + "\n").collect(),
        false => taken
            .iter()
            .map(|(m, _)| m.text())
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let intro = "New messages in your gitfold inbox (each is taken: it won't be shown again):\n\n";
    let code = match args.claude_hook {
        // Waited, and the time ran out first.
        None if wait && taken.is_empty() => TIMED_OUT,
        None => {
            out!("{text}")?;
            0
        }
        Some(_) if text.is_empty() => 0,
        Some(Hook::UserPromptSubmit) => {
            out!("{intro}{text}")?;
            0
        }
        Some(Hook::PostToolUse) => {
            outln!(
                "{{\"hookSpecificOutput\":{{\"hookEventName\":\"PostToolUse\",\"additionalContext\":{}}}}}",
                json_str(&format!("{intro}{text}"))
            )?;
            0
        }
        Some(Hook::Rewake) => {
            eprint!("{intro}{text}");
            2
        }
    };
    // Kept if its reader was gone when printed, to be taken again. (What a pipe
    // took in before its reader left, unread, is gone: as for any command.)
    crate::out::check()?;
    // Printed: now gone for good. One left would be taken again once this
    // process is gone (`message::abandoned`): exit 1, but not for a hook,
    // whose output Claude Code would then drop, the deleted ones with it.
    let mut left = false;
    for (_, file) in taken {
        if let Err(e) = fs::remove_file(&file) {
            eprintln!(
                "warning: deleting {} once taken: {e} (it may be delivered again)",
                file.display()
            );
            left = true;
        }
    }
    Ok(if left && args.claude_hook.is_none() {
        1
    } else {
        code
    })
}

/// An exclusive lock on `dir`'s `.waiting` file, if no one else holds it.
fn lock(dir: &Path) -> Result<Option<fs::File>> {
    fs::create_dir_all(dir)?;
    let file = fs::File::create(dir.join(".waiting"))?;
    // SAFETY: a plain syscall on an open descriptor.
    let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0;
    Ok((!held).then_some(file))
}

/// `gitfold send`: leaves a message in the inbox of branch `to`: `from:`
/// (default: the current workspace, else `user`) and `time:` headers,
/// `subject:` if given, then the text (`-`: read from stdin).
pub fn send(repo: &Path, args: SendArgs) -> Result<()> {
    let SendArgs {
        to,
        text,
        from,
        subject,
    } = args;
    let from = from.unwrap_or_else(|| sender(repo));
    let body = match text.as_slice() {
        [dash] if dash == "-" => std::io::read_to_string(std::io::stdin())?,
        words => words.join(" "),
    };
    let common_dir = git::init(repo)?;
    if !git::branch_exists(&to) {
        let refused = crate::refusal::Refusal::NotFound;
        return Err(refused.error(no_branch(&common_dir, repo, &to)));
    }
    deliver(&common_dir, &to, &from, subject.as_deref(), &body)?;
    outln!("sent to {to}")?;
    Ok(())
}

/// The variable a Claude Code session's SessionStart hook sets to the branch
/// of the workspace the session started in (`claude::parent`).
pub const SENDER_ENV: &str = "GITFOLD_FROM";

/// Who a message sent without `--from` is from: the workspace of the agent
/// sending it. In a Claude Code session that's the one it started in
/// (`GITFOLD_FROM`), even after its shell `cd`'d into another workspace to
/// look at it; except in a workspace made for a Claude worktree
/// (`worktree-<name>`) other than the session's own: there the commands are a
/// subagent's, at home (a subagent's `cd` doesn't last). Without the
/// variable, the workspace the command runs in; outside any, `user`.
fn sender(repo: &Path) -> String {
    let here = super::branch_or_current(None, repo).ok();
    let session = std::env::var(SENDER_ENV).ok().filter(|b| !b.is_empty());
    match (here, session) {
        (Some(here), Some(session))
            if here != session && super::claude::is_worktree_branch(&here) =>
        {
            here
        }
        (_, Some(session)) => session,
        (Some(here), None) => here,
        (None, None) => "user".to_string(),
    }
}

/// Why `send` can't reach `to`, with who it can: the workspaces' branches,
/// the parent of the workspace it is sent from marked, so an agent that took
/// a sender's name (`from: lead`) for an address finds the branch to use.
fn no_branch(common_dir: &Path, repo: &Path, to: &str) -> String {
    let mut branches: Vec<String> = crate::state::list(common_dir)
        .map(|stored| stored.into_iter().map(|w| w.branch).collect())
        .unwrap_or_default();
    branches.sort();
    branches.dedup();
    if branches.is_empty() {
        return format!("no branch {to}");
    }
    let parent = super::branch_or_current(None, repo)
        .ok()
        .and_then(|branch| {
            let tree = crate::tree::Tree::read(common_dir).ok()?;
            tree.parent(&branch)
                .map(|p| crate::tree::short(p).to_string())
        });
    let named: Vec<String> = (branches.into_iter())
        .map(|b| match parent.as_deref() == Some(b.as_str()) {
            true => format!("{b} (your parent)"),
            false => b,
        })
        .collect();
    format!("no branch {to}; workspaces: {}", named.join(", "))
}

/// Leaves a message from `from` in the inbox of branch `to` (see the module
/// doc): `send`'s, and gitfold's own (`fs::views::notices`).
pub fn deliver(
    common_dir: &Path,
    to: &str,
    from: &str,
    subject: Option<&str>,
    body: &str,
) -> Result<()> {
    let dir = inbox_dir(common_dir, to)?;
    fs::create_dir_all(&dir)?;
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    let mut text = format!(
        "from: {}\ntime: {}\n",
        one_line(from),
        rfc3339(now.as_secs())
    );
    if let Some(subject) = subject {
        text += &format!("subject: {}\n", one_line(subject));
    }
    text.push('\n');
    text += body;
    if !body.ends_with('\n') {
        text.push('\n');
    }
    let name = format!("{:020}-{}", now.as_nanos(), workspace_id(from));
    let tmp = dir.join(format!(".new-{}-{name}", std::process::id()));
    {
        use std::io::Write;
        let mut file = fs::File::create_new(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    // Linked, not renamed, into place: a message of the same name (the same
    // sender in the same nanosecond) is never replaced.
    let mut attempt = 0;
    let delivered = loop {
        let target = match attempt {
            0 => dir.join(&name),
            n => dir.join(format!("{name}-{n}")),
        };
        match fs::hard_link(&tmp, &target) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 100 => attempt += 1,
            other => break other,
        }
    };
    let _ = fs::remove_file(&tmp);
    delivered.with_context(|| format!("delivering to {to}"))?;
    Ok(())
}

/// The arguments of `gitfold inbox`.
#[derive(clap::Args)]
pub struct InboxArgs {
    /// The workspace's branch (default: the workspace you are in).
    pub branch: Option<String>,
    /// If there are none, wait for one.
    #[arg(long)]
    pub wait: bool,
    /// With --wait: give up after this many seconds, printing nothing (exit
    /// 124).
    #[arg(long, value_name = "SECS", requires = "wait")]
    pub timeout: Option<u64>,
    /// Only list them, taking nothing: sender and subject (or first line),
    /// one per line; nothing if there are none.
    #[arg(long, conflicts_with = "wait")]
    pub peek: bool,
    /// One JSON object per message: {"file", "headers", "body"}.
    #[arg(long)]
    pub json: bool,
    /// Hand them to a Claude Code hook: `user-prompt-submit` (as context),
    /// `post-tool-use` (as `additionalContext`), or `rewake` (an async
    /// `Stop` hook with `asyncRewake`: waits for one, then wakes the idle
    /// session). See plugins/gitfold/skills/gitfold/SKILL.md.
    #[arg(long, value_enum, value_name = "EVENT", conflicts_with = "peek")]
    pub claude_hook: Option<Hook>,
}

/// The arguments of `gitfold send`.
#[derive(clap::Args)]
pub struct SendArgs {
    /// The recipient's branch.
    pub to: String,
    /// The message (`-`: read it from stdin).
    #[arg(required = true)]
    pub text: Vec<String>,
    /// Who it is from (default: the workspace you are in, else `user`).
    #[arg(long)]
    pub from: Option<String>,
    #[arg(short, long)]
    pub subject: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_saturate() {
        assert!(deadline(None).is_none());
        assert!(deadline(Some(u64::MAX)).is_none(), "overflow: no deadline");
        assert!(deadline(Some(5)).is_some());
    }
}
