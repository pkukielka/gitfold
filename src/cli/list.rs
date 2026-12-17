//! `gitfold list` (the workspaces, their changes and activity) and `gitfold
//! changes` (one workspace's changed paths; with `-- PATH`, who is changing
//! those paths).

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;

use super::tree::{landed_said, paused_few};
use super::write_path;
use crate::follow;
use crate::git;
use crate::mount_table;
use crate::settings;
use crate::state::retire::{base_note, check_name};
use crate::state::status;
use crate::state::task::TaskDir;
use crate::state::{self, StateDir};
use crate::store::Store;
use crate::tree::Tree;

/// `gitfold changes`: the uncommitted changes of a workspace relative to
/// its base (normally its branch's tip), untracked files included and ignored
/// ones not, whatever is staged: what `git add -A` and `git diff --cached
/// --name-status <base>` would print, paths quoted as git quotes them, or
/// NUL-terminated and unquoted (`-z`). With `--stat`, each line also has the
/// lines added and removed (`-` for binary files), as `git diff --numstat`,
/// and a summary line follows, as `git diff --shortstat`. Read from its stored
/// state, without listing the tree; mounted or not. A branch never opened has
/// none.
pub fn changes(repo: &Path, args: ChangesArgs) -> Result<()> {
    let ChangesArgs {
        branch,
        nul,
        stat,
        paths: _,
    } = args;
    let name = &super::branch_or_current(branch, repo)?;
    check_name(name)?;
    let common_dir = git::init(repo)?;
    let state = StateDir::of(&common_dir, name);
    if !state.opened() {
        git::require_branch(name)?;
        return Ok(());
    }
    let store = Store::default();
    let s = status::status(&store, &state)?;
    let note = base_note(name, &s.base, mount_table::mounted(&common_dir));
    if !note.is_empty() {
        eprintln!("note: {name}: {note}; changes are against the stored base");
    }
    let mut out = crate::out::buffered();
    let changes = s.changes(&store);
    let mut total = (0, 0);
    for &(change, path) in &changes {
        write!(out, "{}\t", change.letter())?;
        if stat {
            match s.line_counts(&store, &state, change, path)? {
                Some((added, removed)) => {
                    write!(out, "{added}\t{removed}\t")?;
                    total = (total.0 + added, total.1 + removed);
                }
                None => write!(out, "-\t-\t")?,
            }
        }
        write_path(&mut out, path, nul)?;
        // Each line counted costs a diff: sent at once, so a reader gone
        // (`| head`) is seen before the next one, and none more are worked
        // out (see `out`).
        if stat {
            out.flush()?;
            if crate::out::gone() {
                return Ok(());
            }
        }
    }
    if stat && !nul && !changes.is_empty() {
        writeln!(out, "{}", shortstat(changes.len(), total))?;
    }
    out.flush()?;
    Ok(())
}

/// `gitfold changes -- PATH…`: who is changing `paths`, one line per branch
/// and path, `BRANCH\tcommitted|uncommitted\tPATH`, sorted by path. git
/// itself matches the paths, as typed (pathspecs taken literally, relative
/// to the current directory), and the paths printed are from the
/// repository's root, as `git diff --name-only` prints them; paths git
/// refuses are refused with what git says (exit 1). Committed: the branch's
/// own commits (since it diverged from its parent, if that still exists,
/// else from main: `git::default_compare_target`) on branches not merged
/// into main; with no main branch, only uncommitted. Uncommitted: what
/// `gitfold changes` says of each workspace. Its exit code: 1 if a
/// workspace or branch was skipped (an incomplete answer).
pub fn who_changes(repo: &Path, args: ChangesArgs) -> Result<i32> {
    let common_dir = git::init(repo)?;
    let here = super::here()?;
    // git checks the paths first, once: listing an empty index (one that
    // doesn't exist). If it fails, what git says is all that is said.
    let dir = TempDir::new()?;
    if let Err(e) = ls_files(&here, &dir.0.join("none"), &args.paths) {
        let failed = e.downcast::<git::cmd::Failed>()?;
        match failed.stderr.trim() {
            "" => eprintln!("{failed}"),
            said => eprintln!("{said}"),
        }
        return Ok(1);
    }
    // Each workspace's uncommitted paths, and its note if any.
    let mounted = mount_table::mounted(&common_dir);
    let store = Store::default();
    let mut workspaces = Vec::new();
    // Workspaces and branches that couldn't be read: an incomplete answer.
    let mut skipped = 0;
    for w in state::list(&common_dir)? {
        if !w.state.opened() {
            continue;
        }
        match status::status(&store, &w.state) {
            Ok(s) => {
                let note = base_note(&w.branch, &s.base, mounted);
                let paths: Vec<Vec<u8>> = s.changed.into_iter().chain(s.deleted).collect();
                workspaces.push((w.branch, paths, note));
            }
            Err(e) => {
                eprintln!("skipping workspace {}: {e:#}", w.branch);
                skipped += 1;
            }
        }
    }
    let all = workspaces.iter().flat_map(|(_, paths, _)| paths);
    let matching = matching(&here, all, &args.paths, &dir)?;
    let mut lines = BTreeSet::new();
    match git::default_compare_target(&common_dir)? {
        Some(main) => skipped += committed(&here, &common_dir, &main, &args.paths, &mut lines)?,
        None => eprintln!("note: no main branch to compare with: uncommitted changes only"),
    }
    for (branch, paths, note) in workspaces {
        let mut found = false;
        for path in paths.into_iter().filter(|p| matching.contains(p)) {
            lines.insert((path, branch.clone(), "uncommitted"));
            found = true;
        }
        if found && !note.is_empty() {
            eprintln!("note: {branch}: {note}; changes are against the stored base");
        }
    }
    let mut out = crate::out::buffered();
    for (path, branch, kind) in &lines {
        write!(out, "{branch}\t{kind}\t")?;
        write_path(&mut out, path, args.nul)?;
    }
    out.flush()?;
    if skipped > 0 {
        eprintln!("incomplete: {skipped} workspace(s) or branch(es) skipped (see above)");
        return Ok(1);
    }
    Ok(0)
}

/// Adds to `lines` the paths matching `typed` that each branch not merged
/// into `main` changed in its own commits: since it diverged from its
/// parent, if that still exists, else from `main`. A branch with no history
/// shared with that (as `gh-pages` often has) changes nothing there. How
/// many branches it skipped (git couldn't diff them).
fn committed(
    here: &git::cmd::Here,
    common_dir: &Path,
    main: &str,
    typed: &[String],
    lines: &mut BTreeSet<(Vec<u8>, String, &str)>,
) -> Result<usize> {
    let tree = crate::tree::Tree::read(common_dir)?;
    // Whether the repository's history is whole (not a shallow clone).
    let whole = OnceCell::new();
    let mut skipped = 0;
    let no_merged = format!("--no-merged={main}");
    let args = [
        "for-each-ref",
        &no_merged,
        "--format=%(refname:lstrip=2)",
        "refs/heads",
    ];
    let branches = git::cmd::output(common_dir, &args)?;
    for branch in branches.split(|b| *b == b'\n').filter(|r| !r.is_empty()) {
        let branch = String::from_utf8_lossy(branch);
        let from = match tree.parent(&branch) {
            Some(parent) if !tree.parent_gone(&branch) => parent,
            _ => main,
        };
        let to = format!("refs/heads/{branch}");
        let range = format!("{from}...{to}");
        let diff = [
            "--literal-pathspecs",
            "diff",
            "--name-only",
            "--no-relative",
            "-z",
            "--no-renames",
            &range,
            "--",
        ];
        let args: Vec<&str> = (diff.into_iter())
            .chain(typed.iter().map(String::as_str))
            .collect();
        // One branch git can't diff doesn't hide the others.
        match git::cmd::output_of(&mut here.command(), &args, None) {
            Ok(out) => {
                for path in out.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                    lines.insert((path.to_vec(), branch.to_string(), "committed"));
                }
            }
            Err(_) if unrelated(common_dir, from, &to, &whole) => {}
            Err(e) => {
                eprintln!("skipping branch {branch}: {e:#}");
                skipped += 1;
            }
        }
    }
    Ok(skipped)
}

/// Whether `a` and `b` have no history in common (`git merge-base` exits 1),
/// in a repository whose history is whole: in a shallow clone the common
/// part may just be cut off (asked of git once, kept in `whole`). False if
/// git can't tell.
fn unrelated(common_dir: &Path, a: &str, b: &str, whole: &OnceCell<bool>) -> bool {
    let quiet = |args: &[&str]| {
        (git::cmd::command(common_dir).args(args))
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
    };
    let no_merge_base = quiet(&["merge-base", a, b]).is_some_and(|o| o.status.code() == Some(1));
    no_merge_base
        && *whole.get_or_init(|| {
            quiet(&["rev-parse", "--is-shallow-repository"])
                .is_some_and(|o| o.status.success() && o.stdout.trim_ascii() == b"false")
        })
}

/// Which of `paths` (from the root) match `typed`, as git matches them: they
/// go into throwaway indexes in `dir` (no objects written), which `git
/// ls-files` lists.
fn matching<'a>(
    here: &git::cmd::Here,
    paths: impl Iterator<Item = &'a Vec<u8>>,
    typed: &[String],
    dir: &TempDir,
) -> Result<HashSet<Vec<u8>>> {
    let empty = git::with_repo(|repo| gix::ObjectId::empty_blob(repo.object_hash()));
    let entry = format!("100644 {empty} 0\t");
    let update: Vec<&str> = (git::cmd::PLAIN_INDEX.into_iter())
        .chain(["update-index", "-z", "--index-info"])
        .collect();
    let mut matching = HashSet::new();
    for (n, index) in without_clashes(paths).iter().enumerate() {
        let file = dir.0.join(format!("index{n}"));
        let mut info = Vec::new();
        for path in index {
            info.extend(entry.as_bytes());
            info.extend(*path);
            info.push(0);
        }
        let mut command = here.command();
        command.env("GIT_INDEX_FILE", &file);
        git::cmd::output_of(&mut command, &update, Some(info))?;
        let out = ls_files(here, &file, typed)?;
        matching.extend(
            out.split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(<[u8]>::to_vec),
        );
    }
    Ok(matching)
}

/// `git ls-files` of the index at `index` (none there: an empty one), from
/// the current directory: its paths matching `typed`, NUL-terminated.
fn ls_files(here: &git::cmd::Here, index: &Path, typed: &[String]) -> Result<Vec<u8>> {
    let args: Vec<&str> = (git::cmd::PLAIN_INDEX.into_iter())
        .chain(["ls-files", "-z", "--full-name", "--"])
        .chain(typed.iter().map(String::as_str))
        .collect();
    let mut command = here.command();
    command.env("GIT_INDEX_FILE", index);
    git::cmd::output_of(&mut command, &args, None)
}

/// `paths` in sets that an index can hold: none with both a path and one
/// below it (`d` and `d/x`, as when a workspace replaced a directory with a
/// file); normally one set.
fn without_clashes<'a>(paths: impl Iterator<Item = &'a Vec<u8>>) -> Vec<BTreeSet<&'a [u8]>> {
    let mut sets: Vec<BTreeSet<&[u8]>> = Vec::new();
    for path in paths {
        let below = [path.as_slice(), b"/"].concat();
        let fits = |set: &BTreeSet<&[u8]>| {
            !state::ancestors(path).any(|a| set.contains(a))
                && (set.range(below.as_slice()..).next()).is_none_or(|p| !p.starts_with(&below))
        };
        match sets.iter_mut().find(|set| fits(set)) {
            Some(set) => {
                set.insert(path);
            }
            None => sets.push(BTreeSet::from([path.as_slice()])),
        }
    }
    sets
}

/// A directory of its own in the system's temporary directory, removed
/// when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<TempDir> {
        // Not the pid alone: one left by a killed run could be in the way.
        let pid = std::process::id();
        let nanos = (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH))
            .map_or(0, |d| d.subsec_nanos());
        // Absolute: git opens GIT_INDEX_FILE from the work tree's top.
        let dir = std::path::absolute(std::env::temp_dir())?
            .join(format!("gitfold-changes-{pid}-{nanos}"));
        fs::create_dir(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The summary `git diff --shortstat` prints: ` 2 files changed, 3
/// insertions(+), 1 deletion(-)`, leaving out zero counts unless both are.
fn shortstat(files: usize, (added, removed): (u32, u32)) -> String {
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut out = format!(" {} changed", plural(files as u64, "file", "files"));
    if added > 0 {
        out += &format!(", {}(+)", plural(added.into(), "insertion", "insertions"));
    }
    if removed > 0 {
        out += &format!(", {}(-)", plural(removed.into(), "deletion", "deletions"));
    }
    out
}

/// How long ago `time` was, briefly: `40s`, `12m`, `3h`, `5d`.
fn age(time: SystemTime) -> String {
    let secs = SystemTime::now()
        .duration_since(time)
        .map_or(0, |d| d.as_secs());
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// When the workspace stored in `state` (its newest upper entry `newest`,
/// task folder `task`) last changed: that entry, its deletion log, its
/// branch's reflog (commits: committed files leave upper), or its task folder.
fn last_change(state: &StateDir, newest: Option<SystemTime>, task: &TaskDir) -> Option<SystemTime> {
    let mtime = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok();
    let reflog = state.common_dir.join("logs/refs/heads").join(&state.branch);
    [newest, mtime(state.markers()), mtime(reflog), task.newest()]
        .into_iter()
        .flatten()
        .max()
}

/// How long `gitfold list --paused-notes` asks git, well within the time
/// the mounted gitfold gives it (`daemon::pauses`).
const PAUSED_NOTES_FOR: Duration = Duration::from_secs(60);

/// `gitfold list --paused-notes`, which the mounted gitfold runs
/// (`daemon::pauses`): a `status::paused_line` for each branch that follows
/// its parent, saying why following is paused, if it is. Those on stdin
/// (what it wrote last) are written again if they are of the state the
/// branch is in now (`follow::pause_state`); git is asked about the others
/// that lack commits of their parent. One that can't be worked out is said
/// on stderr and left out: `gitfold list` asks about it itself.
fn paused_notes(common_dir: &Path) -> Result<()> {
    let mut kept = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut kept)?;
    let kept = status::parse_paused(&kept);
    let local = settings::Local::read_checked(common_dir)?;
    let tree = Tree::of_config(&local);
    let roots = follow::roots_state(&tree.root_refs());
    // The state of `branch` now, if it follows a parent that exists.
    let state = |local: &settings::Local, branch: &str| {
        let parent = tree.parent(branch).filter(|_| tree.follows(branch))?;
        let (tip, onto) = (
            git::branch_tip(branch).ok()?.id,
            git::resolve(parent).ok()?.id,
        );
        let state = follow::pause_state(local, branch, parent, (tip, onto), &roots);
        Some((state, tip, onto))
    };
    // Git is asked for so long: the rest is the next pass's, which is given
    // what this one wrote (one killed for taking too long writes nothing).
    let until = Instant::now() + PAUSED_NOTES_FOR;
    for branch in tree.with_parents() {
        // Its reader gone (the mount): no one to work them out for.
        if crate::out::gone() {
            break;
        }
        let Some((of, tip, onto)) = state(&local, branch) else {
            continue;
        };
        let note = match kept.get(branch) {
            Some((kept_of, note)) if *kept_of == of => note.clone(),
            // On its parent's tip, or with all its commits: nothing to ask.
            _ if !follow::behind(common_dir, onto, tip)? => None,
            _ if Instant::now() >= until => continue,
            _ => {
                let note = paused_few(common_dir, &tree, branch, tip, onto);
                // Worked out while it changed: of neither state for sure.
                let now = state(&settings::Local::read(common_dir), branch);
                if now.map(|(now, ..)| now) != Some(of.clone()) {
                    continue;
                }
                match note {
                    Ok(note) => note,
                    Err(e) => {
                        eprintln!("{branch}: {e:#}");
                        continue;
                    }
                }
            }
        };
        out!("{}", status::paused_line(branch, &of, note.as_deref()))?;
    }
    Ok(())
}

/// `gitfold list`: the repository's workspaces and their uncommitted changes,
/// with the tree of branches (spec section 8): each branch under its parent,
/// whether it follows it, and a note when something needs doing.
pub fn list(repo: &Path, args: ListArgs) -> Result<()> {
    let ListArgs {
        stat,
        counts: count_here,
        by_creator,
        json,
        all,
        paused_notes: for_the_mount,
    } = args;
    if for_the_mount {
        return paused_notes(&git::init(repo)?);
    }
    // Worked out here (each base's tree loaded) only when asked.
    let count_here = count_here || stat;
    let common_dir = git::init(repo)?;
    // The tree is extra: a config it can't read doesn't hide the workspaces.
    let tree = Tree::read(&common_dir).unwrap_or_else(|e| {
        log::warn!("the tree of branches: {e:#}");
        Tree::default()
    });
    let local = settings::Local::read(&common_dir);
    let workspaces = state::list(&common_dir)?;
    let creators = local.creators();
    let rows = match by_creator {
        true => rows_by_creator(&creators, workspaces),
        false => rows(&tree, workspaces),
    };
    if rows.is_empty() {
        // JSON: no lines.
        if !json {
            outln!("no workspaces")?;
        }
        return Ok(());
    }
    let store = Store::default();
    let mount = (mount_table::mount_of(&common_dir).ok()).flatten();
    let mounted = mount.is_some();
    // What the mounted gitfold tells of each: whether it is open, and its
    // counts, which it holds the trees for; and why following is paused.
    let (told, kept) = match mounted.then(|| daemon_list(&common_dir)).flatten() {
        // With the roots' tips, part of the state each of its notes is of.
        Some((told, kept)) => {
            let roots = follow::roots_state(&tree.root_refs());
            (Some(told), Some((kept, roots)))
        }
        None => (None, None),
    };
    let kept = kept.as_ref().map(|(kept, roots)| (kept, roots.as_str()));
    // With nothing mounted, the counts the last mounted gitfold left, those
    // that may not hold any more marked: no one here loads a tree for them.
    let left = match mounted || count_here {
        true => None,
        false => (fs::read_to_string(status::kept_file(&common_dir)).ok()).and_then(|left| {
            let base = |branch: &str| status::base_as_written(&StateDir::of(&common_dir, branch));
            status::parse_kept(&left, base)
        }),
    };
    // Whether a workspace is open, if known: none is with nothing mounted.
    let open = |branch: &str| match mounted {
        true => Some(told.as_ref()?.get(branch)?.open),
        false => Some(false),
    };
    // Not open while others may be: what the table leaves out, or marks.
    let not_open = |branch: &str| mounted && open(branch) == Some(false);
    // The table: the open workspaces and what they sit under, unless all
    // are asked for, or which are open isn't known (nothing mounted, or
    // what is didn't tell: all show then).
    let (rows, hidden) = match all || json || told.is_none() {
        true => (rows, 0),
        false => open_rows(rows, |branch| !not_open(branch)),
    };
    if hidden > 0 {
        eprintln!("gitfold: {hidden} not open, not shown: `gitfold list -a` shows all");
    }
    if rows.is_empty() {
        outln!("no open workspaces")?;
        return Ok(());
    }
    let mut uncounted = false;
    let lines = match stat {
        true => format!(" {:>8} {:>8}", "+lines", "-lines"),
        false => String::new(),
    };
    if !json {
        outln!(
            "{:<40} {:>8} {:>8} {:>8}{lines}  {:<12} {:>6}  {:<6}  status",
            "branch",
            "changed",
            "deleted",
            "ignored",
            "base",
            "last",
            "follow"
        )?;
    }
    for (depth, branch, workspace) in rows {
        // Its reader gone (`| head`): no more rows to work out (see `out`).
        if crate::out::gone() {
            break;
        }
        let name = match depth {
            0 => branch.clone(),
            _ => format!("{}└─ {branch}", "   ".repeat(depth - 1)),
        };
        let follow = match tree.parent(&branch) {
            Some(_) if tree.follows(&branch) => "on",
            Some(_) => "off",
            None => "",
        };
        let mut notes = tree_notes(&common_dir, &tree, &local, kept, &branch);
        // Shown under its creator: what it is built on, said, unless that is
        // its creator, as its place says already.
        if by_creator
            && let Some(parent) = up(&tree, &branch)
            && creators.get(&branch).map(String::as_str) != Some(parent)
        {
            notes.insert(0, format!("built on {parent}"));
        }
        // A branch without a workspace: its tree columns only.
        let (mut counts, mut base, mut last, mut task) = (
            ["-".to_string(), "-".into(), "-".into()],
            "-".to_string(),
            "-".to_string(),
            None,
        );
        let mut lines = match stat {
            true => format!(" {:>8} {:>8}", "-", "-"),
            false => String::new(),
        };
        // The same, as values (`--json`).
        let mut row = JsonRow {
            branch: &branch,
            workspace: workspace.is_some(),
            path: (workspace.is_some())
                .then(|| mount.as_ref().map(|m| m.join(&branch)))
                .flatten(),
            parent: tree
                .parent(&branch)
                .map(|p| p.strip_prefix("refs/heads/").unwrap_or(p)),
            follows: tree.parent(&branch).map(|_| tree.follows(&branch)),
            creator: creators.get(&branch).map(String::as_str),
            ..JsonRow::default()
        };
        if let Some(w) = workspace {
            // Its counts and when it last changed: worked out here when
            // asked, else the mounted gitfold's, or with nothing mounted
            // those the last one left (`list` answers at once then), else
            // none (`-`).
            let told = (told.as_ref().or(left.as_ref())).and_then(|t| t.get(&w.branch));
            let (stale, since, told_last) =
                told.map_or((false, Duration::ZERO, None), |t| (t.stale, t.age, t.last));
            let worked_out = count_here.then(|| status::status(&store, &w.state));
            let told = match count_here {
                true => None,
                false => told.and_then(|t| t.counts.as_ref()),
            };
            // Said first, before what its base's note says.
            row.open = open(&w.branch);
            let not_open = not_open(&w.branch);
            if not_open {
                notes.insert(0, "not open".to_string());
            }
            let base_id = match &worked_out {
                Some(Ok(s)) => Ok(s.base),
                Some(Err(e)) => Err(anyhow::anyhow!("{e:#}")),
                None => w.state.read_base().map(|c| c.id),
            };
            let base_id = match base_id {
                Ok(id) => id,
                Err(e) => {
                    if json {
                        row.error = Some(format!("{e:#}"));
                        row.notes = notes;
                        outln!("{}", row.json())?;
                        continue;
                    }
                    // Its tree notes all the same.
                    let notes = notes.iter().map(|n| format!("; {n}")).collect::<String>();
                    outln!("{name:<40} unreadable ({e:#}); id {}{notes}", w.state.id)?;
                    continue;
                }
            };
            let newest = match (&worked_out, told) {
                (Some(Ok(s)), _) => {
                    if stat {
                        let (mut added, mut removed) = (0, 0);
                        for (change, path) in s.changes(&store) {
                            if let Some((a, r)) = s.line_counts(&store, &w.state, change, path)? {
                                (added, removed) = (added + a, removed + r);
                            }
                        }
                        lines = format!(" {:>8} {:>8}", format!("+{added}"), format!("-{removed}"));
                        row.lines = Some((added, removed));
                    }
                    row.counts = Some([s.changed.len(), s.deleted.len(), s.ignored]);
                    s.newest
                }
                (_, Some(Ok(counts))) => {
                    row.counts = Some(*counts);
                    row.stale = stale;
                    told_last
                }
                // The gitfold mounted, or last mounted, can't count it
                // (objects missing in a partial clone, an unreadable
                // setting): why, said, unless that may not hold any more.
                (_, Some(Err(why))) if mounted || !stale => {
                    notes.push(format!(
                        "not counted: {why}; `--stat` fetches what's missing"
                    ));
                    told_last
                }
                _ => {
                    uncounted = true;
                    // If no one told when its files last changed, not
                    // looked for here: a walk of its upper.
                    told_last
                }
            };
            if let Some(n) = row.counts {
                // Changed since they were counted, or perhaps (left by a
                // gitfold no longer mounted), and not about to be counted
                // again (a workspace being written to would flicker): about
                // that many.
                let about = if row.stale && (!mounted || since >= STALE_SHOWN) {
                    "~"
                } else {
                    ""
                };
                counts = n.map(|n| format!("{n}{about}"));
            }
            let dir = TaskDir::with(&local, &common_dir, &w.branch);
            row.last = last_change(&w.state, newest, &dir);
            last = row.last.map_or("-".into(), age);
            task = dir.status();
            row.base = Some(base_id.to_string());
            base = base_id.to_hex_with_len(12).to_string();
            let note = base_note(&w.branch, &base_id, mounted);
            if !note.is_empty() {
                notes.insert(usize::from(not_open), note.to_string());
            }
        }
        if json {
            row.status = task;
            row.notes = notes;
            outln!("{}", row.json())?;
            continue;
        }
        // What the agent says it is doing, then what gitfold notes.
        let notes = notes.join("; ");
        let status = match (task, notes.as_str()) {
            (Some(status), "") => status,
            (Some(status), notes) => format!("{status} ({notes})"),
            (None, "") => String::new(),
            (None, notes) => format!("({notes})"),
        };
        let [changed, deleted, ignored] = counts;
        let line = format!(
            "{name:<40} {changed:>8} {deleted:>8} {ignored:>8}{lines}  {base:<12} {last:>6}  \
             {follow:<6}  {status}"
        );
        outln!("{}", line.trim_end())?;
    }
    if uncounted {
        eprintln!(
            "gitfold: change counts `-`: {}; `gitfold list --stat` works them out here",
            match (mounted, told.is_some()) {
                (true, true) => "the mounted gitfold is still counting them (run it again shortly)",
                (true, false) =>
                    "the mounted gitfold didn't tell them (it is older than this gitfold: mount \
                     again; or busy)",
                (false, _) => "not mounted, and the gitfold last mounted left none that hold",
            }
        );
    }
    Ok(())
}

/// One row of `gitfold list --json`, a JSON object a line.
#[derive(Default)]
struct JsonRow<'a> {
    branch: &'a str,
    /// It has a workspace (else it is listed for the tree only).
    workspace: bool,
    /// The workspace's directory, if mounted.
    path: Option<PathBuf>,
    /// The branch it is built on, as recorded (a local branch's name, else
    /// the full ref), and whether it follows it.
    parent: Option<&'a str>,
    follows: Option<bool>,
    /// The branch of the workspace whose Claude Code session made it.
    creator: Option<&'a str>,
    /// Its workspace is open in the mount; none if it has no workspace, or
    /// the mounted gitfold didn't tell.
    open: Option<bool>,
    /// Its base commit.
    base: Option<String>,
    /// Changed, deleted, ignored; none if not known.
    counts: Option<[usize; 3]>,
    /// The workspace changed since the mounted gitfold counted them (it is
    /// counting again), or may have: nothing is mounted, and what the last
    /// one left isn't known to hold.
    stale: bool,
    /// Lines added and removed (`--stat`).
    lines: Option<(u32, u32)>,
    last: Option<SystemTime>,
    /// What its agent says it is doing.
    status: Option<String>,
    notes: Vec<String>,
    /// Why its workspace can't be read.
    error: Option<String>,
}

impl JsonRow<'_> {
    fn json(&self) -> String {
        use super::inbox::json_str;
        let string = |s: Option<&str>| s.map_or("null".to_string(), json_str);
        let number = |n: Option<usize>| n.map_or("null".to_string(), |n| n.to_string());
        let flag = |b: Option<bool>| b.map_or("null".to_string(), |b| b.to_string());
        let counts = |i: usize| number(self.counts.map(|c| c[i]));
        let last = (self.last)
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as usize);
        let notes: Vec<String> = self.notes.iter().map(|n| json_str(n)).collect();
        let mut out = format!(
            "{{\"branch\":{},\"workspace\":{},\"path\":{},\"parent\":{},\"follows\":{},\
             \"creator\":{},\"base\":{},\"changed\":{},\"deleted\":{},\"ignored\":{},\
             \"last\":{},\"status\":{},\"notes\":[{}],\"stale\":{},\"open\":{}",
            json_str(self.branch),
            self.workspace,
            string(self.path.as_deref().and_then(Path::to_str)),
            string(self.parent),
            flag(self.follows),
            string(self.creator),
            string(self.base.as_deref()),
            counts(0),
            counts(1),
            counts(2),
            number(last),
            string(self.status.as_deref()),
            notes.join(","),
            self.stale,
            flag(self.open),
        );
        if let Some((added, removed)) = self.lines {
            out += &format!(",\"added\":{added},\"removed\":{removed}");
        }
        if let Some(e) = &self.error {
            out += &format!(",\"error\":{}", json_str(e));
        }
        out.push('}');
        out
    }
}

/// How long `gitfold list` waits for the mounted gitfold's answer.
const LIST_WAIT: Duration = Duration::from_secs(2);

/// How old counts out of date are before the table marks them (`~`): the
/// mounted gitfold counts again within seconds of being asked.
const STALE_SHOWN: Duration = Duration::from_secs(5);

/// What the mounted gitfold tells of each workspace, and of why following
/// is paused, if it does (`Request::List`): not if it is too old to know
/// the request, or doesn't answer within `LIST_WAIT`.
fn daemon_list(common_dir: &Path) -> Option<(HashMap<String, status::Told>, status::Paused)> {
    let request = crate::daemon::control::Request::List;
    match crate::daemon::control::request(common_dir, &request, Some(LIST_WAIT)) {
        Ok(Some(report)) => Some((status::parse_list(&report), status::parse_paused(&report))),
        Ok(None) => None,
        Err(e) => {
            log::debug!("asking the mounted gitfold for its list: {e:#}");
            None
        }
    }
}

/// The branches `gitfold list` shows, in order, each with how deep it sits
/// and its workspace: the workspaces, and the branches with a parent or
/// children (never every branch). Each sits under its parent; the root's
/// children, and branches whose parent isn't shown or is gone, at the top.
fn rows(
    tree: &Tree,
    workspaces: Vec<state::Stored>,
) -> Vec<(usize, String, Option<state::Stored>)> {
    let with_parents = tree.with_parents().into_iter();
    let also = with_parents.flat_map(|b| [Some(b), up(tree, b)].into_iter().flatten());
    rows_under(workspaces, also.map(String::from).collect(), |b| {
        up(tree, b).map(String::from)
    })
}

/// Of `rows`, the workspaces `open` holds for and the rows they sit under,
/// and how many workspaces that leaves out.
fn open_rows<W>(
    rows: Vec<(usize, String, Option<W>)>,
    open: impl Fn(&str) -> bool,
) -> (Vec<(usize, String, Option<W>)>, usize) {
    // From the last: a row less deep than the last one kept is what that
    // one sits under (the rows between are as deep as it, or deeper).
    let (mut under, mut hidden) = (0, 0);
    let keep = |(depth, branch, workspace): &(usize, String, Option<W>)| {
        let keep = *depth < under || (workspace.is_some() && open(branch));
        match keep {
            true => under = *depth,
            false => hidden += usize::from(workspace.is_some()),
        }
        keep
    };
    let mut rows: Vec<_> = rows.into_iter().rev().filter(keep).collect();
    rows.reverse();
    (rows, hidden)
}

/// `rows` by creator (`gitfold list --by-creator`): the workspaces, and the
/// branches they were made from (`gitfoldCreatedIn`), each under its creator;
/// one made from no workspace, or whose creator is gone, at the top.
fn rows_by_creator(
    creators: &BTreeMap<String, String>,
    workspaces: Vec<state::Stored>,
) -> Vec<(usize, String, Option<state::Stored>)> {
    let creator = |b: &str| (creators.get(b)).filter(|c| git::branch_exists(c)).cloned();
    let also = workspaces
        .iter()
        .filter_map(|w| creator(&w.branch))
        .collect();
    rows_under(workspaces, also, creator)
}

/// The rows of `workspaces` and branches `also`, each under the branch `up`
/// gives for it, if shown, else at the top.
fn rows_under(
    workspaces: Vec<state::Stored>,
    also: Vec<String>,
    up: impl Fn(&str) -> Option<String>,
) -> Vec<(usize, String, Option<state::Stored>)> {
    let mut shown: BTreeMap<String, Option<state::Stored>> = (workspaces.into_iter())
        .map(|w| (w.branch.clone(), Some(w)))
        .collect();
    for branch in also {
        shown.entry(branch).or_default();
    }
    // The branches under each shown branch, by name; under `None`, the top.
    let mut under: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for branch in shown.keys() {
        let parent = up(branch).filter(|p| shown.contains_key(p));
        (under.entry(parent).or_default()).push(branch.clone());
    }
    let level = |depth, branches: Vec<String>| branches.into_iter().rev().map(move |b| (depth, b));
    let mut stack: Vec<(usize, String)> =
        level(0, under.remove(&None).unwrap_or_default()).collect();
    let mut rows = Vec::new();
    loop {
        let Some((depth, branch)) = stack.pop() else {
            // Left over: a cycle a hand-edited config may hold (T4), at the top.
            match under.pop_first() {
                Some((_, branches)) => stack.extend(level(0, branches)),
                None => break,
            }
            continue;
        };
        if let Some(children) = under.remove(&Some(branch.clone())) {
            stack.extend(level(depth + 1, children));
        }
        let workspace = shown.get_mut(&branch).and_then(Option::take);
        rows.push((depth, branch, workspace));
    }
    rows
}

/// The parent of `branch` it is shown under: a local branch, not the root,
/// that exists.
fn up<'a>(tree: &'a Tree, branch: &str) -> Option<&'a str> {
    let parent = tree.parent(branch)?.strip_prefix("refs/heads/")?;
    (Some(parent) != tree.root() && !tree.parent_gone(branch)).then_some(parent)
}

/// What needs doing about `branch` in the tree, in a few words: its parent
/// landed (as last checked and recorded: `follow::landed_recorded`), is
/// gone, or following it is paused (a conflict recorded, or commits pushed:
/// as `gitfold parent` says). The last is what the mounted gitfold keeps
/// (`kept`), if it is of the branch's state now; else asked of git, only
/// when the parent has commits the branch lacks.
fn tree_notes(
    common_dir: &Path,
    tree: &Tree,
    local: &settings::Local,
    kept: Option<(&status::Paused, &str)>,
    branch: &str,
) -> Vec<String> {
    let Some(parent) = tree.parent(branch) else {
        return Vec::new();
    };
    let gone = tree.parent_gone(branch);
    let mut notes = Vec::new();
    let landed = (follow::landed_recorded(local, branch, !gone))
        .filter(|to| to != parent && !tree.root_refs().iter().any(|r| r == parent));
    match (landed, gone) {
        (Some(to), _) => notes.push(landed_said(parent, &to, gone)),
        (None, true) => notes.push("parent gone".to_string()),
        (None, false) => {}
    }
    if !gone && tree.follows(branch) {
        let paused = || -> Result<Option<String>> {
            let (onto, tip) = (git::resolve(parent)?.id, git::branch_tip(branch)?.id);
            if onto == tip {
                return Ok(None);
            }
            // What the mounted gitfold keeps, if it is of this state: no
            // git asked.
            if let Some((kept, roots)) = kept
                && let Some((state, few)) = kept.get(branch)
                && *state == follow::pause_state(local, branch, parent, (tip, onto), roots)
            {
                return Ok(few.clone());
            }
            paused_few(common_dir, tree, branch, tip, onto)
        };
        match paused() {
            Ok(Some(few)) => notes.push(few),
            Ok(None) => {}
            Err(e) => log::warn!("{branch}: whether it can take its parent's commits: {e:#}"),
        }
    }
    notes
}

/// The arguments of `gitfold list`.
#[derive(clap::Args)]
pub struct ListArgs {
    /// Also the lines added and removed, in total, and the change counts
    /// worked out here, not as the mounted gitfold tells them (it loads
    /// each workspace's base tree and reads every changed file: seconds or
    /// more on a large repository).
    #[arg(long)]
    pub stat: bool,
    /// The change counts worked out here. Still taken, no longer shown:
    /// `list` has them from the mounted gitfold, or what it left, and
    /// --stat works them out.
    #[arg(long, hide = true)]
    pub counts: bool,
    /// One JSON object a line instead of the table, for tools: each branch
    /// with its parent and creator (the trees, both ways), workspace path,
    /// base, counts (null when not known), last change, notes, and whether
    /// its workspace is open (every one is listed).
    #[arg(long)]
    pub json: bool,
    /// Each workspace under the one whose Claude Code session made it (a
    /// subagent's under its agent's), whatever it is built on, instead of
    /// under its parent.
    #[arg(long)]
    pub by_creator: bool,
    /// Every workspace, not only those open in the mount and what they sit
    /// under (all show anyway with nothing mounted, and with --json).
    #[arg(short, long)]
    pub all: bool,
    /// For the mounted gitfold, which keeps them for `list`: why following
    /// is paused, for each branch that follows its parent, given those
    /// kept on stdin.
    #[arg(long, hide = true, conflicts_with_all = ["stat", "counts", "json", "by_creator", "all"])]
    pub paused_notes: bool,
}

/// The arguments of `gitfold changes`.
#[derive(clap::Args)]
pub struct ChangesArgs {
    /// The workspace's branch (default: the workspace you are in).
    pub branch: Option<String>,
    /// End each line with NUL instead of a newline, paths unquoted.
    #[arg(short = 'z')]
    pub nul: bool,
    /// Also the lines added and removed per path (`-` for binary files),
    /// as `git diff --numstat`, and a summary line (not with -z; not with
    /// -- PATH).
    #[arg(long, conflicts_with = "paths")]
    pub stat: bool,
    /// Instead: who is changing these paths, on every branch (committed:
    /// its own commits, since its parent if it has one that still exists,
    /// else not yet in main) and in every workspace (uncommitted).
    #[arg(last = true, value_name = "PATH")]
    pub paths: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn shortstat_as_git() {
        assert_eq!(shortstat(1, (1, 0)), " 1 file changed, 1 insertion(+)");
        assert_eq!(shortstat(2, (0, 3)), " 2 files changed, 3 deletions(-)");
        assert_eq!(
            shortstat(3, (2, 1)),
            " 3 files changed, 2 insertions(+), 1 deletion(-)"
        );
        assert_eq!(shortstat(1, (0, 0)), " 1 file changed");
    }

    #[test]
    fn ages() {
        let ago = |s| SystemTime::now() - Duration::from_secs(s);
        assert_eq!(age(ago(5)), "5s");
        assert_eq!(age(ago(125)), "2m");
        assert_eq!(age(ago(3 * 3600 + 5)), "3h");
        assert_eq!(age(ago(5 * 86400)), "5d");
        assert_eq!(
            age(SystemTime::now() + Duration::from_secs(60)),
            "0s",
            "the future"
        );
    }

    #[test]
    fn open_rows_and_what_they_sit_under() {
        let row = |depth, branch: &str, workspace: bool| {
            (depth, branch.to_string(), workspace.then_some(()))
        };
        let rows = vec![
            row(0, "a", true),
            row(1, "a1", false),
            row(2, "a2", true),
            row(1, "a3", true),
            row(0, "b", true),
            row(1, "b1", true),
            row(0, "c", true),
        ];
        let (shown, hidden) = open_rows(rows, |b| matches!(b, "a2" | "c" | "a1"));
        let names: Vec<&str> = shown.iter().map(|(_, b, _)| b.as_str()).collect();
        // `a1` has no workspace: shown for `a2` under it only.
        assert_eq!(names, ["a", "a1", "a2", "c"]);
        assert_eq!(hidden, 3, "a3, b and b1");
    }
}
