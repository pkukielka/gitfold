//! Following at an agent's safe moments, and its presence
//! (layers-design/15-tree-spec.md, section 3): `gitfold parent --claude-hook
//! EVENT`. Session start, each turn start and each tool call mark the agent
//! present in its workspace, session end and a subagent's stop unmark it (see
//! `state::agents`); at turn start its branch takes its parent's new
//! commits, if it follows it, and what happened becomes the agent's context.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::cwd;
use crate::cli::hook::field;
use crate::cli::tree::{Followed, follow_once};
use crate::follow::moved_said;
use crate::git;
use crate::state::StateDir;
use crate::tree::Tree;

/// The Claude Code hooks `gitfold parent` serves.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ParentHook {
    SessionStart,
    SessionEnd,
    SubagentStop,
    UserPromptSubmit,
    /// After each tool call: marks its agent (a subagent, or the session)
    /// present, as the inbox hook of that event does (for a plugin without it).
    PostToolUse,
}

/// `gitfold parent --claude-hook EVENT`: nothing outside a workspace; its
/// exit code: 1 for an error inside one (`hook::failed`).
pub fn parent_hook(event: ParentHook) -> i32 {
    match run(event, &crate::cli::hook::input()) {
        Ok(()) => 0,
        Err(e) => crate::cli::hook::failed("gitfold parent --claude-hook", e),
    }
}

fn run(event: ParentHook, input: &str) -> Result<()> {
    let Some((repo, state)) = workspace(input) else {
        return Ok(());
    };
    let session = field(input, "session_id");
    match event {
        ParentHook::SessionStart => {
            remember_sender(&repo);
            mark(&state, session.as_deref())
        }
        ParentHook::SessionEnd => unmark(&state, session.as_deref()),
        // Its session's own presence stays.
        ParentHook::SubagentStop => unmark(&state, field(input, "agent_id").as_deref()),
        ParentHook::UserPromptSubmit => {
            mark(&state, session.as_deref())?;
            let common_dir = git::init(&repo)?;
            out!("{}", turn_start(&common_dir, &state, session.as_deref())?)?;
            Ok(())
        }
        ParentHook::PostToolUse => mark(&state, field(input, "agent_id").or(session).as_deref()),
    }
}

/// Has `gitfold send` sign the session's messages with the workspace it
/// started in (`GITFOLD_FROM`), wherever its shell has `cd`'d since: Claude
/// Code runs the shell commands of the session, its subagents included, with
/// what a SessionStart hook writes to `$CLAUDE_ENV_FILE`. Best effort: without
/// it, `send` signs with the workspace a command runs in, as before.
fn remember_sender(repo: &Path) {
    let Some(file) = std::env::var_os("CLAUDE_ENV_FILE") else {
        return;
    };
    let Ok(branch) = crate::cli::branch_or_current(None, repo) else {
        return;
    };
    let quoted = format!("'{}'", branch.replace('\'', r"'\''"));
    let line = format!("export {}={quoted}\n", crate::cli::inbox::SENDER_ENV);
    let written = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&file)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    if let Err(e) = written {
        log::debug!("writing {}: {e}", Path::new(&file).display());
    }
}

/// The git directory and the state of the workspace the hook with `input`
/// runs in, if it runs in one. Found without opening the repository: an
/// `inbox` hook opens the one of its own directory.
fn workspace(input: &str) -> Option<(PathBuf, StateDir)> {
    let repo = git::discover(&cwd(input).ok()?).ok()?;
    let branch = crate::cli::branch_or_current(None, &repo).ok()?;
    // `<common>/worktrees/gitfold-ws-<id>` (see `branch_or_current`).
    let common_dir = repo.parent()?.parent()?;
    let state = StateDir::of(common_dir, &branch);
    Some((repo, state))
}

/// A tool call (`inbox --claude-hook post-tool-use`, with `input`): its
/// agent (a subagent's own id, else its session's) is present in the
/// workspace it runs in, if it runs in one.
pub fn tool_used(input: &str) -> Result<()> {
    let id = field(input, "agent_id").or_else(|| field(input, "session_id"));
    let Some((_, state)) = workspace(input) else {
        return Ok(());
    };
    mark(&state, id.as_deref()).context("marking the agent present")
}

/// Marks agent `id` present in the workspace of `state` (see
/// `state::agents`).
fn mark(state: &StateDir, id: Option<&str>) -> Result<()> {
    id.map_or(Ok(()), |id| state.mark_agent(id))
}

fn unmark(state: &StateDir, id: Option<&str>) -> Result<()> {
    id.map_or(Ok(()), |id| state.unmark_agent(id))
}

/// What the agent of the workspace of `state` is told at its turn start,
/// its branch having followed its parent (`follow_once`): a move in full, a
/// pause in full once (to each session), then a one-line reminder each turn
/// while it lasts; a parent that looks merged noted once.
fn turn_start(common_dir: &Path, state: &StateDir, session: Option<&str>) -> Result<String> {
    let branch = &state.branch;
    let session = session.unwrap_or_default();
    // A tree that can't be read: said plainly, once (to each session), and
    // what the daemon kept told all the same.
    let followed = match Tree::read(common_dir) {
        Ok(tree) => follow_once(common_dir, branch, &tree),
        Err(e) => Followed::Noted(format!("can't read the tree of branches: {e:#}")),
    };
    // Moves made while no agent was here (the daemon's): taken after
    // `follow_once`, which waits for one under way (not when the tree
    // can't be read: then whatever is kept by now).
    let mut out = match state.take_followed()? {
        Some(said) => format!("gitfold: since your last turn, {said}"),
        None => String::new(),
    };
    out += &match followed {
        Followed::Nothing => {
            state.set_told(session, None)?;
            String::new()
        }
        Followed::Moved(took) => {
            state.set_told(session, None)?;
            format!("gitfold: {}", moved_said(branch, &took.told()))
        }
        Followed::Landed(took) => {
            state.set_told(session, None)?;
            format!("gitfold: {}", took.told())
        }
        // Told once (to each session).
        Followed::Noted(said) => match state.told(session).as_deref() == Some(&said) {
            true => String::new(),
            false => {
                state.set_told(session, Some(&said))?;
                format!("gitfold: {said}\n")
            }
        },
        Followed::Paused { full, short, .. } => {
            match state.told(session).as_deref() == Some(&short) {
                true => {
                    format!("gitfold: following still paused: {short} (see `gitfold parent`)\n")
                }
                false => {
                    state.set_told(session, Some(&short))?;
                    format!("gitfold: following paused: {full}\n")
                }
            }
        }
    };
    Ok(out)
}
