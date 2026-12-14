//! Claude Code's worktrees as gitfold workspaces: its `WorktreeCreate` and
//! `WorktreeRemove` hooks (`gitfold branch --claude-hook worktree-create`,
//! `gitfold remove --claude-hook worktree-remove`), which replace its own
//! `git worktree` logic.
//!
//! For a repository not used with gitfold they do what Claude Code would: a
//! git worktree in `.claude/worktrees/<name>`. One used with gitfold but not
//! mounted is mounted again where `gitfold mount` last mounted it, or else
//! refused: a full checkout of it is what gitfold is there to avoid.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::cwd;
use crate::cli::hook::{field, field_at};
use crate::git;
use crate::mount_table;
use crate::state::state_root;

/// Claude Code's branch name for its worktree `name` (as bin/gitfold's
/// fallback names it too), kept so a worktree
/// named like a branch of the repository (`main`) is never that branch's
/// workspace.
fn branch_of(name: &str) -> String {
    format!("worktree-{name}")
}

/// Whether `branch` is one this plugin named for a Claude Code worktree
/// (`branch_of`): a session started there, or a subagent's home.
pub fn is_worktree_branch(branch: &str) -> bool {
    branch.starts_with("worktree-")
}

/// `WorktreeCreate`: makes worktree `name` of the repository of the session's
/// directory and prints its path, the only thing on stdout, which Claude Code
/// reads. A workspace of branch `worktree-<name>` when the repository is
/// mounted, or was. A new branch starts where Claude Code would start it
/// (`base`), and remembers the workspace whose session made it, if any
/// (`gitfold list --by-creator`: a subagent under its agent).
pub fn worktree_create() -> Result<()> {
    let input = std::io::read_to_string(std::io::stdin())?;
    let name = field(&input, "name").context("no \"name\" in the hook's input")?;
    let cwd = cwd(&input)?;
    let repo = crate::cli::repo_at(&cwd)?;
    let common_dir = git::init(&repo)?;
    let branch = branch_of(&name);
    let exists = git::branch_exists(&branch);
    let mount = crate::cli::mount::mount_or_again(&common_dir)?;
    // Used with gitfold, but no mount point recorded (an older gitfold's).
    ensure!(
        mount.is_some() || !state_root(&common_dir).exists(),
        "{} is used with gitfold but not mounted: mount it (`gitfold mount`) for a workspace, \
         rather than a full checkout",
        common_dir.display()
    );
    // Worked out (and fetched for) only for a branch made now.
    let base = match exists {
        true => None,
        false => base(&cwd, &common_dir),
    };
    let path = match mount {
        Some(mount) => {
            let path = mount.join(&branch);
            if !exists {
                crate::cli::branch::check_new(&common_dir, &branch)?;
                crate::cli::branch::create(&repo, &branch, base.as_deref())?;
                // Made from a workspace (an agent's session): it is the
                // creator; else none, not one a branch of this name had before.
                // Only `list` reads it: not worth failing the worktree for.
                let creator = crate::cli::branch_or_current(None, &repo).ok();
                if let Err(e) = crate::settings::set_created_in(&repo, &branch, creator.as_deref())
                {
                    log::warn!("{branch}: recording what made it: {e:#}");
                }
            }
            // Looking it up opens it.
            let meta = fs::metadata(&path)
                .with_context(|| format!("opening workspace {}", path.display()))?;
            ensure!(meta.is_dir(), "{} is not a workspace", path.display());
            path
        }
        // Kept as bin/gitfold's fallback does it, for when gitfold can't run.
        None => {
            // As Claude Code: below the top of the worktree the session is in.
            let top = git::work_tree().context("the session is in no worktree")?;
            let path = top.join(".claude/worktrees").join(&name);
            if !path.join(".git").exists() {
                let at = path.to_str().context("a worktree path that isn't UTF-8")?;
                let mut args = match exists {
                    true => vec!["worktree", "add", at, &branch],
                    false => vec!["worktree", "add", "-b", &branch, at],
                };
                if !exists {
                    args.extend(base.as_deref());
                }
                git::cmd::output(&repo, &args)?;
            }
            path
        }
    };
    outln!("{}", path.display())?;
    Ok(())
}

/// Where a new worktree's branch starts, as Claude Code starts its own (its
/// `worktree.baseRef`): by default ("fresh") the remote's default branch,
/// `origin/HEAD`, if the repository has one, fetched first if it wasn't today
/// (`refresh`); with "head", or without one, the session's HEAD (`None`). The
/// commit, not the ref: a branch made from a remote-tracking ref would track
/// it.
fn base(cwd: &Path, common_dir: &Path) -> Option<String> {
    if base_ref(cwd).as_deref() == Some("head") {
        return None;
    }
    refresh(common_dir);
    git::resolve("refs/remotes/origin/HEAD")
        .ok()
        .map(|commit| commit.id.to_string())
}

/// How long ago the repository may have last fetched for `refresh` to skip.
const FETCHED_WITHIN: Duration = Duration::from_secs(24 * 3600);

/// How long `refresh` waits for its fetch.
const FETCH_WAIT: Duration = Duration::from_secs(5);

/// Keeps `origin/HEAD` current as Claude Code does for a "fresh" base: if the
/// repository hasn't fetched in the last day (its `FETCH_HEAD`), fetches the
/// default branch, for five seconds at most, asking for nothing (no terminal:
/// a session of its own; no askpass program); else, or if that fails, the
/// ref as it is.
fn refresh(common_dir: &Path) {
    // Not empty: a fetch empties it as it starts, so one killed (here, at 5 s)
    // doesn't count.
    let fetched = fs::metadata(common_dir.join("FETCH_HEAD")).is_ok_and(|meta| {
        meta.len() > 0
            && (meta.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age < FETCHED_WITHIN))
    });
    let default = git::cmd::command(common_dir)
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim_end().to_string());
    let Some(branch) = default.as_deref().and_then(|d| d.strip_prefix("origin/")) else {
        return;
    };
    if fetched {
        return;
    }
    let mut command = git::cmd::command(common_dir);
    command
        .args([
            "fetch",
            "--no-tags",
            "--no-auto-maintenance",
            "origin",
            branch,
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // No controlling terminal for ssh to ask on; a group to stop as one.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let started = Instant::now();
    while matches!(child.try_wait(), Ok(None)) {
        if started.elapsed() > FETCH_WAIT {
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
            log::warn!("fetching origin/{branch}: no answer within {FETCH_WAIT:?}; as it was");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Where Claude Code keeps managed settings on Linux: this file, then the
/// `*.json` files of `managed-settings.d` beside it, merged in name order (a
/// later one wins).
const MANAGED: &str = "/etc/claude-code/managed-settings.json";

/// Claude Code's `worktree.baseRef` for a session in `cwd`: from the first of
/// its settings that sets it, as it ranks them: managed, the project's local
/// settings (at the root of the main checkout, also for a session in a
/// worktree), the project's shared settings (in the session's directory), the
/// user's.
fn base_ref(cwd: &Path) -> Option<String> {
    let mut managed: Vec<PathBuf> = fs::read_dir(Path::new(MANAGED).with_extension("d"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".");
            name.ends_with(".json") && !name.starts_with('.')
        })
        .collect();
    managed.sort();
    managed.insert(0, PathBuf::from(MANAGED));
    // The main checkout: what holds the git common directory, the repository's
    // own work tree (not that of a worktree, a workspace's included).
    let main = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim_end()))
        .filter(|common| common.file_name() == Some(".git".as_ref()))
        .and_then(|common| Some(common.parent()?.to_path_buf()));
    let user = (std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")));
    // Highest rank first; managed files the other way round (the last wins).
    let files = (managed.into_iter().rev().map(Some))
        .chain([
            Some(
                main.unwrap_or_else(|| cwd.to_path_buf())
                    .join(".claude/settings.local.json"),
            ),
            Some(cwd.join(".claude/settings.json")),
            user.map(|dir| dir.join("settings.json")),
        ])
        .flatten();
    files.into_iter().find_map(|file| {
        let settings = fs::read_to_string(file).ok()?;
        field_at(&settings, &["worktree", "baseRef"])
    })
}

/// `WorktreeRemove`: removes the worktree at `worktree_path` (Claude Code asks
/// once the user chose to, or the worktree is clean), discarding its changes
/// as Claude Code does; its branch stays. A workspace in use (the session's
/// shell still in it) is waited for briefly. Unmounted, a workspace is
/// removed all the same, if the session's repository (`cwd`) was last
/// mounted where it is (`unmounted_workspace`).
pub fn worktree_remove() -> Result<()> {
    let input = std::io::read_to_string(std::io::stdin())?;
    let path = PathBuf::from(
        field(&input, "worktree_path").context("no \"worktree_path\" in the hook's input")?,
    );
    let session = cwd(&input);
    // The hook starts in the worktree; from in there, it is in use.
    std::env::set_current_dir("/")?;
    if !path.exists() {
        // Gone, unless its repository isn't mounted.
        let Some((repo, branch)) = session.ok().and_then(|s| unmounted_workspace(&s, &path)) else {
            return Ok(());
        };
        return crate::cli::remove::remove(&repo, removal(branch));
    }
    let repo = crate::cli::repo_at(&path)?;
    let common_dir = git::init(&repo)?;
    let mount = mount_table::mount_of(&common_dir)?;
    if mount.is_some_and(|m| path.starts_with(m)) {
        let branch = crate::cli::branch_or_current(None, &repo)?;
        return crate::cli::remove::remove(&repo, removal(branch));
    }
    let path = path.to_str().context("a worktree path that isn't UTF-8")?;
    git::cmd::output(&common_dir, &["worktree", "remove", "--force", path]).map(drop)
}

/// The workspace of `branch` removed, its changes discarded (as Claude Code
/// does), waiting briefly while it is in use.
fn removal(branch: String) -> crate::cli::remove::RemoveArgs {
    crate::cli::remove::RemoveArgs {
        name: Some(branch),
        force: true,
        check: false,
        wait: 10,
        claude_hook: None,
    }
}

/// The repository of directory `session` and the branch whose workspace
/// `path` is, if that repository isn't mounted, `path` is a workspace's
/// path where it was last mounted (`gitfold.mountpoint`), and that workspace
/// is stored.
fn unmounted_workspace(session: &Path, path: &Path) -> Option<(PathBuf, String)> {
    let repo = git::discover(session).ok()?;
    let common_dir = git::init(&repo).ok()?;
    if mount_table::mount_of(&common_dir).ok()?.is_some() {
        return None;
    }
    let last = crate::settings::Local::read(&common_dir).mountpoint()?;
    // A workspace's name below it, not the mount point itself or a way out.
    let rel = path.strip_prefix(&last).ok()?;
    let names = rel.components().map(|c| match c {
        std::path::Component::Normal(name) => name.to_str(),
        _ => None,
    });
    let branch = names.collect::<Option<Vec<_>>>()?.join("/");
    if branch.starts_with('@') || crate::state::retire::check_name(&branch).is_err() {
        return None;
    }
    let stored = crate::state::StateDir::of(&common_dir, &branch)
        .dir
        .exists();
    stored.then_some((repo, branch))
}
