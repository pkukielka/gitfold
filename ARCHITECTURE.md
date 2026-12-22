# Architecture

How gitfold works and why it works that way. Most decisions were made by
measuring; all numbers come from [bench/RESULTS.md](bench/RESULTS.md) (24 cores,
62 GB RAM, Linux 6.12) on three repositories: Apache Spark (27.6k files),
the Linux kernel (97k files) and Chromium (512k files, 4.4 GB at HEAD, 64 GB
pack). User-facing behaviour is described in [README.md](README.md) and, in
detail, [docs/reference.md](docs/reference.md).

Contents: [Goals](#goals-and-non-goals) · [Overview](#overview) ·
[Code map](#code-map) · [Glossary](#glossary) · [Invariants](#invariants) ·
[Decisions](#decisions) · [Rejected ideas](#rejected-ideas-index) ·
[Limitations](#known-limitations) · [Future work](#future-work)

## Goals and non-goals

Goals:

- **Many revisions of a huge repository, side by side.** The motivating case is
  coding agents and code review on 20-40 GB monorepos, where `git worktree add`
  is too slow and too big, and a hand-managed pool of worktrees is too rigid.
- **Look like a normal checkout to an agent.** Agents run `git status`,
  `git diff`, `find`, `grep`/`rg` and read files. Claude Code, for example, runs
  all searches through Bash (its `grep` is an embedded ugrep using ordinary
  syscalls) and after every Bash command runs
  `git status --porcelain --untracked-files=normal` itself with fsmonitor
  disabled (with its "bash edit diff" feature on, also an `--ignored=matching`
  variant). There is no API to hook into: the filesystem must be
  fast at plain `stat`, `readdir` and `read`.
- **Any Linux distribution, no root.**
- **Writable branches** (copy-on-write, diff persisted on disk) without giving up
  the read-only snapshots' speed.

Non-goals for now: macOS and Windows; applying checkout filters
(`.gitattributes` conversions, LFS).

## Overview

```
 agent: find / rg / git ...
          |  syscalls
   Linux VFS + FUSE  ---- dentry, inode and page caches (do most of the work once warm)
          |  /dev/fuse
   fuser worker threads
          |
   fs/mod.rs (FUSE adapter)
          |
   fs/view.rs (what an inode is)
      |                  |                   |                 |
   fs/workspaces/     fs/snapshots.rs     store.rs          fs/content.rs
   names: branches,   @<rev> registry     shared tree       per-inode
   namespaces            |                tables, file ids  read cache
      |                  |                   |                 |
   fs/workspace/         |                   |                 |
   lower + upper view    |                   |                 |
      |                  |                   |                 |
   git/worktree.rs  <----+           git/mod.rs (gitoxide object database)
                                  (lines are calls)

 on disk:  .git/worktrees/gitfold-@<rev>/   snapshot registrations, one per name
           .git/worktrees/gitfold-ws-<id>/   workspace registrations
           .git/gitfold/<id>/                workspace state: base, branch, markers, times, reads, agents/, told/, followed, upper/, tmp/
           .git/gitfold/.tasks/<id>/         task folders (kept after the workspace)
           .git/gitfold/.control             the daemon's control socket
           .git/gitfold/.counts              what `gitfold list` was last told, for when nothing is mounted
           .git/gitfold/.sizes               the sizes of objects, so a tree load reads no pack for them
           .git/gitfold/.views.git/          the views' private repository (objects, view and live-tree refs)
           .git/gitfold-moves/               temporary worktrees of branch moves (git rebase)
           refs/gitfold/<id>                 keeps the workspace base from git gc
           refs/gitfold-base/<branch>        where a branch's own commits start (on its parent)
           branch.<branch>.gitfold*          per-branch settings: parent, following, prewarm, read tracking, records (conflict, move, landing)
```

Names below the root are resolved by `Workspaces::resolve`, one component at a
time: `@<rev>` names are snapshots (or, if refs exist below them, namespace
directories such as `@origin/`), other names are branch workspaces (or branch
namespaces such as `feature/`).

A snapshot is created on the first lookup of its name (`Snapshots::resolve`):

1. resolve the rev to a commit (`git::resolve`);
2. decode every git tree not seen before into the shared store
   (`Store::load_tree`, parallel over subtrees);
3. lay out the snapshot's directories (`Store::dir_table`: one 8-byte `DirRec`
   per directory, holding its tree id and the index of its first subdirectory);
4. stream a git index (`Store::write_index` into `IndexWriter`) and register a
   linked worktree (`worktree::register`);
5. add the name to the root and start a background prewarm walk
   (`prewarm::spawn`).

Nothing per file is stored for a snapshot. An inode number says where its data
lives; for example inode `(3 + 1) << 32 | 17` is directory 17 of slot 3: entry
17 of that snapshot's `DirRec` array gives a tree id, which names a shared
`TreeTable`.

A workspace is opened on the first lookup of an existing local branch
(`Workspaces::open_workspace`):

1. refuse (`EBUSY`) if another worktree has the branch checked out, or is
   rebasing or bisecting it;
2. resume its state from `.git/gitfold/<id>/`, or create it with the branch tip
   as base (`Workspace::open`; the base tree is loaded into the store), and
   point `refs/gitfold/<id>` at the base (`Workspace::pin_base`);
3. register a linked worktree on the branch, writing the index only if the
   registration is new (from the branch tip; git owns it afterwards);
4. add the name, start a prewarm walk and the workspace's sync thread, which
   moves the base to the branch tip whenever git moved it and is idle in the
   workspace (`Workspace::sync`, polling every second).

Then, per request (`fs/workspace/`):

- **read**: resolve the path in the merged view: the upper file if present, else
  the base tree's entry unless a whiteout or an opaque ancestor hides it;
- **write**: copy the file up (under `copy_lock`) on its first modification,
  then write the upper file;
- **delete**: record a whiteout if a lower entry would otherwise show through,
  then remove the upper file.

## Code map

| file | role |
|---|---|
| `src/fs/mod.rs` | FUSE adapter: translates requests and owns kernel-facing policy (TTLs, init flags, `ENOSYS` replies) |
| `src/fs/view.rs` | what an inode is: attributes, lookups, directory listings, content |
| `src/fs/snapshots.rs` | `@<rev>` registry: creating snapshots, listing them per namespace |
| `src/fs/workspaces/mod.rs` | name resolution below the root; workspace and namespace registry; opening workspaces; the sync thread |
| `src/fs/workspaces/busy.rs` | busy marks: branches a request works on, not opened, removed or worked on meanwhile |
| `src/fs/workspaces/requests.rs` | the control requests served on workspaces: forks (with the request lock), applying prewarm and read-tracking settings |
| `src/fs/workspace/mod.rs` | one workspace: merged lower/upper view, lookups, cached listings, reads |
| `src/fs/workspace/write.rs` | copy-up and mutations |
| `src/fs/workspace/nodes.rs` | local id ↔ (parent, name) table, freed on kernel `forget` |
| `src/fs/workspace/rebase.rs` | moving the base to the branch tip invisibly; dropping upper files identical to the base; the branch's own commit steps, for the conflict notices |
| `src/fs/workspace/times.rs` | timestamps of files dropped from upper (committed, or restored unchanged) and of directories removed from it once empty; only the mount uses them |
| `src/fs/workspace/reads.rs` | read tracking: recording the files read in a workspace, for `gitfold overlaps` |
| `src/fs/shared.rs` | shared workspace inodes (the default; `--no-share-inodes`): the inode ↔ file table, demotions pending a retried lookup |
| `src/fs/views/` | `@committed/<branch>` and `@live/<branch>`: which branches a view merges (`members`), the merge by `git merge-tree` in a private repository (`merge`), workspaces as trees for `@live` (`live`, `lives`), the merged tree as files and its summary (`shown`), serving it (`serve`), and keeping it current or resting (`watch`); the conflict notices, on a workspace's new commits (`notices`) |
| `src/fs/names.rs` | telling the kernel when names in the root or a namespace changed |
| `src/fs/content.rs` | per-inode content cache and idle trimmer |
| `src/fs/stats.rs` | operation counters, logged at unmount |
| `src/fs/removal.rs` | removing a workspace or snapshot while mounted |
| `src/store.rs` | shared tree tables, file ids, directory layout, index walk; what is at a path of a tree (`Lower`, `entry_at`) |
| `src/append.rs` | `AppendVec`: the store's append-only vectors, read without locks |
| `src/state/mod.rs` | where a workspace's stored state is (`StateDir`: its id, state directory, registration and base pin; the files in it), ids, its base and branch files, paths below its root, paths meeting (`PathTree`), whether an upper file matches a stored one |
| `src/state/markers.rs` | whiteouts and opaque markers, as an append-only log |
| `src/state/reads.rs` | the read log's format (`gitfold overlaps`) |
| `src/state/agents.rs` | the agents present in a workspace (a file per session, 30 minutes), and what following told them |
| `src/state/status.rs` | a workspace's uncommitted changes, ignored files, last change and line counts, read from its state directory (for `list`, `changes`, `overlaps` and `remove`); whether they may touch some paths (`may_change`, for the conflict notices) |
| `src/state/retire.rs` | the removal rules for a workspace or a snapshot's registration, shared by `remove` and the daemon |
| `src/state/fork.rs` | `branch --with-changes`: copying a workspace's state, registration and index into a new branch |
| `src/state/task.rs` | the task folder (the `.task` link): where it is stored, its `info/exclude` entry, copying it for forks |
| `src/settings.rs` | every setting gitfold keeps in git config (per branch, per repository): typed reading and writing, copying for a fork |
| `src/fsutil.rs` | file helpers: atomic writes, times without following symlinks, copying a tree |
| `src/inode.rs` | inode encoding, path hash, constant timestamp |
| `src/refusal.rs` | why a command refused (typed, with its own exit code), carried over the control socket; every command's exit codes |
| `src/main.rs` | the commands (clap: their help; the arguments are a struct next to each command's code) and their dispatch, exit codes, `M_MMAP_THRESHOLD` |
| `src/inotify.rs` | an inotify watch on one directory (`watch`, `inbox --wait`) |
| `src/git/mod.rs` | thread-local gitoxide handles, tree, blob and ref access, `info/exclude` |
| `src/git/cmd.rs` | running git itself (`command`, `run`, `output`) |
| `src/git/index.rs` | streaming index v4 writer (with cache tree), stat info |
| `src/git/untracked.rs` | filling a worktree's untracked cache after its prewarm walk: `git status` on a copy of the index, exchanged into place (`renameat2`), not under `index.lock`; dropping a cache stamped with an old path |
| `src/git/worktree.rs` | worktree registrations (snapshots, workspaces), base pin refs, git idle check |
| `src/lock.rs` | the repository lock, held by a mounted daemon and by commands working on stored state unmounted |
| `src/git/promisor.rs` | partial clones: fetching what a tree load misses from the promisor remotes |
| `src/git/sizes.rs` | the sizes of objects kept on disk (`.git/gitfold/.sizes`), so a tree load reads no pack for them |
| `src/daemon/mod.rs` | mount point checks, unmount on SIGINT/SIGTERM/SIGHUP, fusermount |
| `src/procs.rs` | processes using a mount (from `/proc`) |
| `src/mount_table.rs` | the mount table: where a gitfold mount is (or a repository's), its source name (the repository) |
| `src/daemon/control.rs` | the daemon's control socket (`remove`, `branch --with-changes`, `prewarm`, `track-reads` and `list` while mounted; stopping and resuming prewarm for `unmount`; its version) |
| `src/daemon/counts.rs` | what `gitfold list` shows of each workspace, kept by the daemon: its change counts, counted again in the background once it changed, and when it last changed; also written to `.git/gitfold/.counts` for `list` with nothing mounted |
| `src/daemon/serve.rs` | the daemon in the foreground: mounting with FUSE, the control requests it answers, until unmounted |
| `src/daemon/follow.rs` | following without an agent: the tree walked every second, `parent B --update --auto` run as a child process |
| `src/daemon/pauses.rs` | why following is paused, per branch, kept by the daemon for `gitfold list`: worked out by `gitfold list --paused-notes` run as a child process, when `list` asks |
| `src/daemon/commit_graph.rs` | the repository's commit-graph kept current by `git commit-graph write`, in the background |
| `src/daemon/sizes.rs` | when the sizes the mount learns are written: once a load is over, and at unmount |
| `src/tree.rs` | the tree of branches: each branch's parent (branch config), the root, resolving parent names, the rules a new parent must pass (no cycle) |
| `src/follow.rs` | moving a branch onto its parent's commits (`parent --update`, `--set`, following): its own commits, the move by git (its ref, or in its workspace through the mount), crash records, pushed commits, conflicts, landings |
| `src/git/rebase.rs` | a branch's commits rebased by `git rebase` in a temporary worktree that checks out only the top-level files |
| `src/prewarm.rs` | background walk of new snapshots and workspaces, in a walker process; the prewarm modes |
| `src/cli/mod.rs` | what commands share: the repository (`repo`), the workspace the current directory is in (`branch_or_current`), printing paths as git quotes them (`quote`, `write_path`), the repository lock or a daemon request (`local_or_daemon`) |
| `src/cli/branch.rs` | `branch` (and its forks; with several `--from`, `git merge` in the new workspace), `prewarm`, `track-reads` |
| `src/cli/tree.rs` | `parent` and `branch --parent`, following once (`follow_once`, for `--update --auto` and the turn start), what is said of moves, pauses and landings, the hints for guessed commands |
| `src/cli/list.rs` | `list` (with the tree of branches) and `changes` (with `-- PATH`: who is changing it, on every branch) |
| `src/cli/remove.rs` | `remove` and `prune` |
| `src/cli/hook.rs` | Claude Code hooks' input: the top-level strings of its JSON |
| `src/cli/claude/mod.rs` | Claude Code's hooks, which run in every repository: what they share |
| `src/cli/claude/worktree.rs` | its `WorktreeCreate`/`WorktreeRemove` hooks (`branch`/`remove --claude-hook`): its worktrees as workspaces of the repository's mount (mounted again at `gitfold.mountpoint` if needed); a git worktree where gitfold isn't used |
| `src/cli/claude/parent.rs` | its presence and turn-start hooks (`parent --claude-hook`): an agent present in its workspace, its branch following at its turn start |
| `src/cli/claude/reads.rs` | its `PreToolUse` hook (`track-reads --claude-hook`): the files its Read tool and Bash commands read, sent to the mount's daemon |
| `src/shell.rs` | what a shell command reads: the files simple viewers and `<` name, from its syntax tree (`rable`) |
| `plugins/gitfold/`, `plugins/gitfold-core/`, `.claude-plugin/marketplace.json` | the Claude Code plugins, each with its skill, its hooks (gitfold's also deliver messages and conflict notices, and track reads) and the launcher they run (`bin/gitfold`, the same in both), which uses a gitfold on `PATH` or downloads the release of its plugin's `VERSION` |
| `.github/workflows/release.yml` | on a version tag, the Linux release binaries (glibc 2.28) the launcher downloads |
| `.github/workflows/check.yml` | on pull requests and pushes to main: rustfmt, clippy (including the `rust-version` check) and the unit tests; the FUSE suites stay local |
| `src/cli/inbox/mod.rs` | `inbox` (and its Claude Code hook outputs) and `send` |
| `src/cli/inbox/message.rs` | the message format: listing, taking and parsing message files |
| `src/cli/inbox/watch.rs` | `watch`: waiting for a change in a task folder |
| `src/cli/overlaps.rs` | `gitfold overlaps`: what a workspace read or changed that changed elsewhere since |
| `src/cli/mount.rs` | `mount` (in the foreground the daemon, `daemon::serve`; else detached, with a log file), `unmount`, `version` |
| `src/bench/` | hidden `bench-read` and `bench-attrs` commands |
| `build.rs` | the build's version (crate version and a hash of its sources; the git commit for `--version`), for `gitfold version` |
| `bench/` | `bench.sh` (native vs mount), `probe.sh` (content reads), `writes.sh` (write workloads), `RESULTS.md` (measurement log) |
| `tests/workspace.sh` | end-to-end workspace test on a scratch clone |
| `tests/rebase.sh` | end-to-end test of rebases with git operations (conflicts, stash, amend, resets, bisect) |
| `tests/manage.sh` | end-to-end test of branch and its forks, list, changes, remove and prune |
| `tests/status.sh` | end-to-end test of what a workspace's status sees: deletions, half-way git operations, ignore rules, modes, nested repositories, the index's cache tree |
| `tests/mount.sh` | end-to-end test of mount and unmount, version, names that appear later, many packs, prewarm |
| `tests/agents.sh` | end-to-end test of overlaps, the task folder, inbox, send, watch, the Claude Code worktree hooks and the plugins' launchers |
| `tests/tree.sh` | end-to-end test of branches built on branches: `parent` and `branch --parent` (the root and name rules), moves, pushed commits, crashes, landing, following at turn start and by the daemon, the tree in `list` |
| `tests/from.sh` | end-to-end test of `branch` with several `--from` (compared with git's own merge), with `-w`, mounting again |
| `tests/views.sh` | end-to-end test of `@committed` and `@live`: members, conflicts, refreshing, resting, the reserved names; the conflict notices |
| `tests/fixture.sh` | the repository each isolated section of manage, status, mount, agents, tree, from and views starts from |
| `tests/run.sh` | runs suites at once (by default all but `workspace.sh`) and sums up; `SECTION` across them |
| `tests/promisor.sh` | end-to-end test of partial clones (fetches, stalls, backoff, remote choice) |
| `tests/race-modes.pl` | helper of `tests/workspace.sh`: lifted modes must stay invisible |
| `tests/cache-tree.pl` | helper of `tests/status.sh`: prints an index's cache tree, to compare with git's |
| `tests/lib.sh` | what the suites share: a directory per run, timeouts, sections, cleanup |

## Glossary

- **Snapshot**: `@<rev>`, showing the tree of a commit, read-only.
- **Workspace**: `<branch>`, a writable view of a branch, made of a lower and an
  upper layer.
- **Base**: the commit whose tree is a workspace's lower layer: the branch tip,
  followed within a second of git moving the branch, once git is idle (see
  **rebase**, **idle**).
- **Rebase** (of a workspace, not `git rebase`): moving the base to the branch's
  new tip without changing what the workspace shows.
- **Stamp**: the mtime and ctime a lower file shows because a rebase or the
  unchanged-file cleanup dropped its upper copy (`times`).
- **Idle** (git in a workspace): HEAD on the branch, no operation stopped
  half-way (merge conflict, rebase, cherry-pick, revert, sequencer, bisect) in
  the worktree's admin directory, and no lock on the index, HEAD, the branch
  ref or `packed-refs` (`worktree::git_busy`).
- **Lower**: the base tree, from the shared store.
- **Upper**: every file that differs from the base, as real files in
  `.git/gitfold/<id>/upper`.
- **Whiteout**: a recorded deleted lower path, so it stays hidden.
- **Opaque**: a directory recreated over a whiteout, or a lower directory
  copied into upper by a rename; its lower children stay hidden.
- **Copy-up**: copying a lower file to upper before its first modification.
- **Workspace id**: the branch name with `%`, `/` and a leading `.` escaped
  (`feature%2Flogin`); names `.git/worktrees/gitfold-ws-<id>` and
  `.git/gitfold/<id>`.
- **Namespace directory**: a directory for one component of longer names
  (`feature/` for branch `feature/x`, `@origin/` for rev `origin/main`).
- **Slot**: an index in the snapshot registry, or (separately) in the workspace
  registry. Every name gets its own slot, even when two names resolve to the
  same commit.
- **Local id**: the per-workspace part of a workspace inode. Derived from the
  path when the entry is first looked up, kept through renames, and freed when
  the kernel forgets the inode; looked up again, the same path gets the same id.
- **Tree table** (`TreeTable`): one decoded git tree, shared by all snapshots
  and workspaces that contain it; identified by a dense **tree id**.
- **File id**: a dense `u32` per distinct (blob, mode). Mode is part of the
  identity because the executable bit and symlink-ness change a file's
  attributes.
- **`DirRec`**: a snapshot's record for one directory (tree id + first
  subdirectory index). A snapshot owns one array of them; a directory's position
  in it is its **dir index**.
- **Tree order**: git's order for tree entries: names compare bytewise, with a
  directory name followed by an implicit `/`. Example: `a.txt`, `a/b`, `a0`
  (because `.` 0x2E < `/` 0x2F < `0` 0x30). It is also the git index's path
  order.
- **Worktree registration**: the admin directory that makes a snapshot
  (`.git/worktrees/gitfold-@<rev>/`) or workspace
  (`.git/worktrees/gitfold-ws-<id>/`) a linked git worktree.
- **Dentry**: the kernel's cached name-to-inode link. A directory inode may have
  only one (one parent).
- **TTL**: how long the kernel may trust a cached entry or attribute without
  asking gitfold again.
- **readdirplus**: a FUSE readdir that also returns each entry's attributes, so
  listing a directory doesn't trigger a separate lookup per entry.
- **Page cache**: the kernel's cache of file contents, shared by everyone who
  reads the same inode.
- **Prewarm**: gitfold walking a new snapshot or workspace through its own
  mount to fill the kernel caches.
- **Parent**: the branch a branch is built on (`branch.<b>.gitfoldParent`, a
  full ref); parents form the **tree of branches**, rooted at the main
  branch (the **root**, from `origin/HEAD`, else `main`, `master`,
  `origin/main` or `origin/master`).
- **Own commits**: a branch's commits since the parent's commit they sit on,
  kept by `refs/gitfold-base/<branch>` (not a workspace's **base**).
- **Move** (of a branch): its own commits replayed onto its parent's tip by
  `git rebase`; **following** is moving by itself at safe moments.
- **View**: `@committed/<branch>` or `@live/<branch>`, a branch merged with
  the branches built on it; a workspace's **live tree** is what `git add -A`
  would stage in it.

## Invariants

Break one of these and something fails, often silently. Most link to the
decision that creates them.

- **Nothing incomplete enters the store.** A tree with anything missing below
  it (a partial clone) isn't stored, so a load after a fetch finds the gaps
  filled rather than a half-decoded tree. ([partial
  clones](#partial-clones-fetching-what-a-load-misses))
- **Index stat data equals `getattr`.** For every file the index records exactly
  the mtime, ctime, inode (low 32 bits), uid, gid, mode and size that `getattr`
  reports. Any change to attributes (timestamps, sizes after checkout filters,
  uid) must change `write_index` too, or `git status` reads every file. For a
  workspace this applies to the index gitfold writes when the registration is
  created (path-hash inodes, constant times); git maintains it afterwards, and
  rebases keep what git recorded true (stamps).
  ([rebases](#workspaces-follow-their-branch-invisible-rebases),
  [index](#a-synthesized-git-index-whose-stat-data-matches-the-filesystem))
- **Snapshot file attributes depend only on (blob, mode).** A snapshot file inode
  is shared by every snapshot that contains it, so nothing per snapshot or per
  path may show in its attributes: one timestamp, link count 1. Unchanged
  workspace files report the same attributes except the inode, the write bits,
  and their stamp once committed.
  ([inodes](#inode-numbers-computed-for-snapshots-path-derived-for-workspaces),
  [timestamps](#constant-timestamps))
- **Every directory inode has exactly one parent.** Directory inodes are per
  slot; never share a slot between two root names.
  ([inodes](#inode-numbers-computed-for-snapshots-path-derived-for-workspaces))
- **Tree tables are in tree order.** The streamed index relies on a depth-first
  walk producing index order, and `TreeTable::find` relies on it for binary
  search. Never re-sort or filter tables without checking both.
  ([store](#shared-content-addressed-store), [index](#a-synthesized-git-index-whose-stat-data-matches-the-filesystem))
- **Snapshots are immutable; workspaces change visibly only through the mount.** That is
  what makes the 1-year TTLs correct for both: the kernel sees every workspace
  change it caches. Nothing may modify `.git/gitfold/` behind the mount, and
  what gitfold itself changes outside a request (rebases, dropping unchanged
  upper files) must not change anything the kernel may have cached: content,
  size, mode, mtime, inode, the set of names. Only the ctime of a file copied up
  by a rebase, the atime of a dropped file, and the times (and, for a directory
  that becomes an upper one, the size) of directories a rebase creates in upper
  or adds files to or removes them from change; git ignores all three.
  ([rebases](#workspaces-follow-their-branch-invisible-rebases),
  [caching](#kernel-caching-does-the-heavy-lifting))
- **Names disappear only through `gitfold remove`**, so their entries can be
  cached long; otherwise listings only grow. A removal tells the kernel to drop
  the entry (`Notifier::inval_entry`) and its directory's listing. When a
  lookup adds a name to the root or a namespace directory, the daemon
  invalidates those directories' cached attributes and listings (`fs::names`);
  their mtime changes too, dropping a listing that was in flight. Their
  negative entries are cached only for dot names.
  ([caching](#kernel-caching-does-the-heavy-lifting))
- **Workspace local ids come from the path.** The index written with a new
  registration uses the same path hash (`inode::path_local`), so it matches
  `stat` after any remount; a rename or a hash collision only costs git a
  re-hash of that file.
  ([workspaces](#writable-workspaces-copy-on-write-inside-gitfold))
- **The workspace on-disk format is a compatibility contract**: the id escaping,
  the layout of `.git/gitfold/<id>/` (`base`, `branch`, `markers`, `times` and
  `reads` record formats, `upper/`), task folders in `.git/gitfold/.tasks/<id>/`
  and the message format of their inboxes (docs/reference.md, "Messages"), the
  base-pinning ref `refs/gitfold/<id>`, the own-commits ref
  `refs/gitfold-base/<branch>` and the per-branch settings in git config
  (`branch.<b>.gitfold*`), the
  registration names `gitfold-@<rev>` (`gitfold-<sha12>` before 0.7, deleted as a
  mount starts) and `gitfold-ws-<id>`, and the path
  hash. Changing any of them needs a migration, or every existing workspace's
  index stops matching (Chromium: 4.4 GB re-hashed). The daemon lock (an
  `flock` on the git common directory, or the `gitfold/.lock` file where that
  isn't supported) is a contract between builds too: changing it makes older
  and newer builds miss each other's daemons.
- **Workspace operations take `layers` before resolving a path**, and keep it
  while acting on the result: creating, removing and renaming exclusively;
  writes, attribute changes, fsync, reads, lookups and each readdirplus page
  shared (`Workspace::page`; concurrent copy-ups are serialized by
  `copy_lock`). Resolving first lets a concurrent
  rename redirect a write or read to another file, and a page served without the
  lock could hand the kernel a node for a just-deleted name, cached for a year.
  `layers` holds everything the view is computed from except upper (base,
  markers, stamps), so a rebase, which takes it exclusively, is atomic for
  every request.
- **Structural changes call `Workspace::changed` afterwards, still holding
  `layers`**: exclusively for create, remove and rename; shared for a copy-up
  turning a lower file into an upper one, where `page` reading the generation
  before building a listing makes one built concurrently count as stale.
  Invalidating first lets a concurrent readdir cache the old listing as
  current. Plain writes and attribute changes don't: listings
  carry no stat data for upper entries and stat them when serving a page.
  ([listing cache](#writable-workspaces-copy-on-write-inside-gitfold))
- **A workspace node is handed out together with the kernel reference it
  stands for** (`Nodes::claim`: lookup, create, mkdir, symlink, and each
  readdirplus entry, given back if it doesn't fit the reply), in one step under
  the node table's lock, because nodes are freed when the kernel's `forget`s bring
  the count to zero. Counting separately raced with `forget` and freed nodes the
  kernel still used (their inodes then answered `ENOENT`). Listings carry names,
  not nodes, so a listing never creates a node the kernel doesn't hold.
- **Copy-ups are serialized** (`copy_lock`): writers hold `layers` shared, and
  two of them copying up the same file could rename a fresh copy over the
  other's first write.
- **Durability and crash ordering:** a workspace write reaches the upper file
  before the reply, `fsync` is passed through, and markers are appended before
  the reply. Order matters where two things change: a whiteout is logged
  *before* the upper file is removed (the upper copy wins until then), copy-ups
  are written in `tmp/` (cleared on open) and renamed into place,
  copy-on-rename syncs its copies before marking the directory opaque and
  clears the whiteouts below only after the marker, `base` is
  written atomically last when a workspace is created, and a worktree
  registration's HEAD is written last (a directory without HEAD, or without an
  index, is rewritten). A rebase first prepares what is valid under both bases,
  then writes the stamps and the new base, then drops what the new base makes
  redundant (opaque markers first, synced: a file dropped below a marker still
  in place would vanish). Atomic writes (`worktree::write_atomic`: base, stamps,
  registrations, marker compaction) are synced before the rename. Marker
  appends and upper removals are not synced (a rebase syncs the copies,
  directories and markers of its step 1 before switching the base), so a power
  loss (unlike a daemon crash) can bring back a file deleted just before it, as on most file systems
  without an explicit sync.
- **`.git` in a workspace root is virtual** and cannot be created, replaced or
  renamed onto.
- **Encoding limits:** file ids fit in `u32` (the index stores the low 32 bits
  of the inode); dir index < `u32::MAX` (`u32::MAX` is the `.git` file);
  snapshot slots must stay below bit 62 (debug-asserted at < 2^29), workspace
  slots below bit 62 too (debug-asserted at < 2^18); workspace local ids use 44 bits, with
  0 for the directory itself and all ones reserved for `.git`.
- **There are no file handles.** `opendir` returns `ENOSYS`, and `open` a
  dummy handle 0 (`ENOSYS` with `--no-share-inodes`, unless `--kernel-open`), so reads
  and writes are addressed by inode, and all state is keyed by inode.
- **Never hold the content-cache lock across decompression**; it serializes
  every read.

## Decisions

Each decision: what we do, why (with the measurement), and what was rejected.

### FUSE, reading straight from the object database

**What:** a FUSE filesystem that reads trees and blobs from the repository's
object database through gitoxide, in-process, with one thread-local repository
handle per thread.

**Why:** checkouts are what we are avoiding. Reading objects in-process is cheap:
spawning `git cat-file` per file costs ~2.4 ms of process startup, while one
long-lived reader fetched 200 random spark files in 37 ms. Decompression is not
a bottleneck either: gitoxide inflates all 4.4 GB of Chromium's files at HEAD in
about 0.66 s on 24 threads (6.6 GB/s, `gitfold bench-read`).

**Rejected:**

- *Kernel overlayfs over some lower layer:* needs `CAP_SYS_ADMIN`; unprivileged
  users can only mount it inside a user namespace, where the mount is invisible
  to processes outside it, and several distributions restrict unprivileged user
  namespaces. FUSE mounts work for any user through the setuid `fusermount3`.
- *Go (go-fuse + go-git):* go-fuse is the more mature FUSE library, but go-git
  is slow and memory-hungry on large repositories, and libgit2 bindings for Go
  are unmaintained. On monorepos the object database is the hot path, so that
  decided it for Rust + gitoxide.
- *FUSE over io_uring (shipped in #97, removed):* a ring per CPU, from a fork of
  fuser. It made three scans at once 6-10% faster, cold scans of ten workspaces
  22% faster, and with kernel opens on, one scan 5% faster and several at once
  15-50% (`bench/RESULTS.md`, 2026-12-14). Not enough for what it cost: a fuser fork to
  maintain, root to turn on the kernel's `enable_uring`, and parked requests
  holding ring entries, which needed rings that grow (#98).

### Shared, content-addressed store

**What:** `store.rs` decodes each git tree once into a `TreeTable` (16-byte
entries plus one name buffer, in tree order), keyed by tree id, and gives each
distinct (blob, mode) a file id. Tree and file ids live in `idmap::IdMap`s
that store only the ids; equality looks up the record by id, and the first 8
bytes of the (random) object id serve as the hash.

Tables and file records are append-only vectors (`append::AppendVec`), so
reading them by id (`Store::tree`, `Store::file`, as every lookup does) takes
no lock, and a long walk over the store, such as `write_index` (70-350 ms on
Chromium) or `dir_table`, holds none. The maps from object ids to ids take no
lock either: a slot is one atomic `u32`, an insert claims it by compare-and-swap,
and a full probe moves to a larger level, so nothing ever moves. A push takes
its index from a counter and publishes in index order. A tree load adds
millions of ids from many threads at once; with one lock (and a table rehashed
under it as it grew) they waited on each other: on a 2.1M-file repository a
warm open took 8.8 s, 1.1 s without. A key has one id; two threads adding it
at once may both push a record, and the loser's is never looked up.

**Why:** snapshots of nearby commits share almost everything. Chromium commits
~6.5 days apart share 81% of trees and 96% of files; ~22 hours apart, over 99%.
A new snapshot only decodes trees it hasn't seen (2-40 ms on Chromium), so
opening it is dominated by writing its index. Daemon heap for Chromium: 59 MB
with one snapshot, 77 MB with four (HEAD, ~1 day, ~2 days and ~1 week older),
82 MB after reads with the idle trimmer. (Measured with the locked store; the
append-only one measures 1-2 MB less, see `bench/store.sh`.)

**Rejected:**

- *A node per entry* (separately allocated, holding its full path, child list,
  hash-map slot and cached listing): ~610 bytes per entry, 342 MB per Chromium
  snapshot, nothing shared between snapshots. Four snapshots would need ~4 GB of
  heap, versus 77 MB now.
- *`HashMap<(ObjectId, EntryKind), u32>` for file ids:* a copy of every object id
  as key cost ~35 MB on Chromium; the id-only table costs ~5 MB.
- *One read-write lock each for tables and file records* (used before):
  `write_index` held both read locks for the whole index build. A tree load's
  writer then waited on it, and parking_lot's lock queues new readers behind a
  waiting writer, so every lookup on every request thread waited for the rest
  of the build. Letting readers skip ahead of waiting writers
  (`read_recursive`) could starve loads under steady lookups. Shorter holds
  would only shorten the wait. Measured on Chromium, with a load of ~15,000
  new trees beside three index builds: the load took 215-271 ms locked,
  113-122 ms lock-free (`bench/store.sh`).
- *`boxcar` for the append-only vectors:* its flag per slot grew a file record
  from 32 to 40 bytes (~3 MB more on Chromium) and slowed the index build by
  ~10%. `AppendVec` publishes a length instead, and long walks read through a
  `View` taken once; the index build stays within ~2% of the locked store's.

### Inode numbers: computed for snapshots, path-derived for workspaces

**What:**

```
root:                    1
snapshot file:           1<<63 | file_id
snapshot directory:      (slot + 1) << 32 | dir_index
snapshot .git file:      (slot + 1) << 32 | u32::MAX
workspace or namespace:  1<<62 | ws_slot << 44 | 0        (the directory itself)
workspace entry:         1<<62 | ws_slot << 44 | local
workspace .git file:     1<<62 | ws_slot << 44 | (2^44 - 1)
shared workspace file:   1<<63 | 1<<61 | hash(blob id, path)   (not with --no-share-inodes)
```

Bit 63 marks snapshot files and bit 62 workspace-registry inodes; snapshot
directory inodes have neither; bit 63 with bit 61 marks shared workspace
files. Workspace inodes need a small node table, covered
in [workspaces](#writable-workspaces-copy-on-write-inside-gitfold), and shared
ones are covered in [shared inodes](#shared-workspace-inodes-swapped-on-estale);
everything below is about snapshots.

**Why:**

- *Files are identified by content*, so the same file has the same inode in
  every snapshot. The kernel then keeps one inode and one page-cache copy for
  all snapshots containing it, which a pool of real worktrees cannot do.
  Grepping a Chromium snapshot ~1 day older than one already grepped added
  44 MB of page cache instead of 4.4 GB.
- *Directories are per slot*, because the kernel allows a directory inode only
  one dentry (parent). Two root names resolving to the same commit (`@HEAD` and
  `@<its sha>`) share their `DirRec` array, but get separate slots, so separate
  directory inodes, and separate worktree registrations: git stamps the
  untracked cache in the index with the work tree's path, and at any other
  warns on every `git status` ("untracked cache is disabled on this system or
  location"), so one index shared by two names warned in one of them.
- *Nothing to look up:* decoding is arithmetic, so snapshots have no inode
  table.

**Rejected:**

- *`hash(commit, path)` inodes with a node table:* the per-node design above.
- *Reusing a slot for a second name of the same commit:* creates a directory
  hardlink (two dentries for one directory inode). An earlier version did this;
  the code review caught it.
- *Workspace slots that stay the same across remounts:* would gain nothing for
  git (reported from a monorepo). Git compares only the inode's low 32 bits
  (with the default `core.checkStat`) and, unless built with `USE_STDEV`, not
  `st_dev`, so the index stat data already survives a remount, and the
  untracked cache too as long as the mount point stays the same.

### Snapshots are real linked worktrees

**What:** each snapshot name (`@<rev>`) gets
`<repo>/.git/worktrees/gitfold-@<rev>/` with `HEAD` (detached at the commit),
`commondir`, `gitdir`, `locked`, `index` and `gitfold`, a marker naming the
commit it was registered for (gitfold touches only directories it marked, or
empty ones; another commit's leftovers are cleared, the reflog kept); the
snapshot's virtual `.git` file points there.

**Why:** every git command works unmodified, including tools that use libgit2
or gitoxide. For writable branches it also brings git's own protection for
checked-out branches for free: git refuses `branch -f`, `branch -D`, `checkout`,
`fetch` into and `rebase` of a branch checked out in another worktree (plumbing
such as `update-ref` bypasses it, which a real worktree tolerates the same way).
`locked` keeps `git worktree prune` from deleting registrations while
unmounted.

**Rejected:**

- *Symlinking `.git` to the repository's `.git`:* the snapshot would share HEAD
  and the index with the main checkout, so `git status` would compare the wrong
  commit and the wrong index.
- *A `git` wrapper on `PATH` translating commands:* fragile, and it wouldn't
  cover tools that link git libraries.

### A synthesized git index whose stat data matches the filesystem

**What:** gitfold writes each snapshot's index itself, with exactly the stat
data `getattr` reports, and with a cache tree. The index is version 4,
streamed.

**Why:** `git status` first `lstat`s every index entry and compares mtime,
ctime, inode, uid, gid and size with the index. When they match, the file is
clean without being read. With matching data, `git status` on spark reads 6
file contents out of 27.6k, and on Chromium it is as fast as native: 0.71 s vs
0.86 s on repeat runs, with the cache tree below (1.13 s before it).

Version 4 prefix-compresses paths: each entry stores how many bytes to drop from
the previous path plus the new suffix. Chromium's index is 38 MB instead of
70 MB. Tree tables keep tree order, and in that order a depth-first walk yields
paths already sorted as the index requires, so entries are written straight to
the output buffer: no collection, no sort, no per-entry allocation. Opening a
nearby Chromium snapshot went from 225 ms (version 2, collect and sort) to
122 ms, and to ~100 ms with the buffer preallocated from the previous index.

The cache tree (the `TREE` extension) records each directory's entry count and
tree id. `git status` compares the index with HEAD's tree, and skips every
directory whose recorded tree id matches HEAD's instead of comparing it entry
by entry. Git writes it on commit, not when it adds stat data, so without it a
fresh registration was compared entry by entry until the first commit. The same
walk writes it (a directory's node precedes its subdirectories'), from entry
counts kept per tree table since loading. Empty subtrees (git never creates
them) get nodes with 0 entries, as git's own `read-tree` writes them; on
Chromium all 46,362 nodes equal git's. A tree object not stored strictly in
git's order (out of order, or a name listed twice) gets an invalid node, which
git works out itself: the index entries written from it come sorted, so
they needn't make up that object (`read-tree` would still record
it; gitfold errs on the safe side). Warm `git status` of a Chromium snapshot:
947 ms without it, 722 ms with it (native 878 ms); the index grows 1.6 MiB
(4%), and opening takes no longer.

**Rejected:**

- *Index version 2 with collect-and-sort:* twice the size, twice the time.
- *Letting git build the index on first `git status`:* git would re-hash every
  file, reading all content (4.4 GB on Chromium).
- *Skipping the index checksum (`index.skipHash`):* considered, not tried. It
  would save the SHA-1 over the index file, but depends on how the reading git version
  treats a missing checksum.

### Constant timestamps

**What:** everything inside a snapshot reports mtime, ctime and atime
2020-01-01, and so do unchanged workspace entries. Only the mount root,
namespace directories (see [caching](#kernel-caching-does-the-heavy-lifting))
and changed (upper) workspace files and directories have real times, which
committed files keep (stamps; see
[rebases](#workspaces-follow-their-branch-invisible-rebases)).

**Why:** a file inode is shared by every snapshot containing that content, so it
can have only one timestamp, and the index must record the same value. Git and
agents don't rely on mtimes in a read-only tree. Workspaces use the same
constant for unchanged (lower) entries, so their index can be synthesized the
same way; changed (upper) files are real files and report their real times,
and keep them once dropped from upper.

Git's untracked cache works on this: it trusts a directory's listing while its
mtime is unchanged and older than the index. A lower directory's names change
only by becoming an upper one (real times from then on); an invisible rebase
changes no names. An upper directory that is a lower one again (removed from
upper once empty) keeps the times it had: with the constant time back, a
listing cached before its names changed would be trusted again. Checked
against uncached runs: files and directories added and removed in lower and
upper directories, `.gitignore` edits, commits, `stash -u`, `clean`, a rebase.
Lower directories never changed, dated 2020-01-01, are never too recent to
trust ("racy"), unlike a fresh native checkout's in its first second.

### Names with slashes: one directory per component

**What:** branch `feature/x` is `<mount>/feature/x` and rev `origin/main` is
`<mount>/@origin/main`, through namespace directories (`feature/`, `@origin/`).
The kernel looks names up one component at a time, so `Workspaces::resolve` walks
them: for a non-`@` name, an existing branch is a workspace, a prefix of
existing branches is a namespace; for an `@` name, a prefix of existing refs
(below `refs/heads/`, `refs/remotes/`, `refs/tags/` or `refs/`) is a namespace,
anything else is resolved as a rev. Non-`@` names with a component starting
with `.` are rejected before any ref lookup (git forbids them in branch names,
and tools probe `.git` and the like constantly); `@` names go to rev
resolution, which logs a failure.

**Why:** real slashes look like the branch names people type. Git forbids
`feature` and `feature/x` coexisting as branches, so at most one prefix of a
path is a branch and the walk is unambiguous. Revs and branches are told apart by
the `@` (`@` names are revs, plain names are branches), so a branch named like a
tag or a SHA never clashes. The price: a branch whose name starts with `@` can't
be opened as a workspace.

**Rejected:**

- *Escaping `/` (e.g. `feature~x`):* unambiguous but not what anyone types.
- *Git's shorthand winning (`@origin` = `origin/HEAD`):* would make `origin/main`
  unreachable; the namespace wins, and `origin/HEAD` is `@origin/HEAD`.
- *Revs limited to one component* (the first version): `@origin/main` needed a
  workaround via the SHA.

### Writable workspaces: copy-on-write inside gitfold

**What:**

- *Layout:* a workspace is a linked worktree on its branch
  (`.git/worktrees/gitfold-ws-<id>`, HEAD `ref: refs/heads/<branch>`). Its state
  is `.git/gitfold/<id>/`: `base` (the commit of the lower layer, the branch's
  last tip), `branch` (the unescaped branch name, for `list`), `upper/` (every
  file that differs from base, as real files),
  `markers` (whiteouts and opaque markers, an append-only log), `times`
  (stamps) and `tmp/` (copy-ups in progress); `refs/gitfold/<id>` keeps
  the base commit from `git gc`, since nothing else references it once the
  branch moves on.
- *Reads* resolve a path in the merged view: upper if present, else the base
  tree's entry from the shared store unless a whiteout or opaque ancestor hides
  it. Directory listings merge both.
- *Writes:* a file is copied up on its first write (or created empty for a
  truncation to zero), under `copy_lock`, written in `tmp/` and renamed into
  place. Deleting a lower entry appends a whiteout; a directory recreated over
  one becomes opaque. Renaming a directory with lower content first copies it
  up and makes it opaque (copy-on-rename, see below); renaming onto an empty
  lower directory makes that one opaque.
- *Inodes* are `ws(slot, local)` with `local` = FNV-1a of the path at first
  lookup (probing on collision), kept through renames by a node table of
  (parent, name), counted per kernel reference and freed on `forget`.
- *Git:* the index is written when the registration is created, from the
  branch tip with path-hash inodes and constant times; afterwards git owns it.

Example: deleting `src/a.c` appends a whiteout for it; `mkdir src` after
`rm -r src` makes `src` opaque; the first write to `b.c` copies it to
`upper/b.c`.

**Why:**

- *Copy-on-write inside gitfold* rather than kernel overlayfs: overlayfs needs
  root or a user namespace (see above), and gitfold must control the lower layer
  (it moves with the branch; see
  [rebases](#workspaces-follow-their-branch-invisible-rebases)).
- *Upper as real files on the repository's filesystem:* simple, moved or
  deleted together with the repository, and inspectable with ordinary tools
  (read-only while mounted). Every write reaches the upper file before the
  reply and `fsync` is passed through, so a daemon crash loses nothing; a host
  crash can lose unsynced file data and the most recent deletions (see the
  durability invariant).
- *Markers as an append-only log:* the first version rewrote the whole whiteout
  set on every change, which made `rm -r` of a large lower directory quadratic.
  Appending (with compaction on open, and in process once the log is mostly
  history) took `rm -r` of spark's 7.5k-file directory to ~0.2 s.
- *Nodes freed on `forget`:* bounds the table to what the kernel holds, and lets
  a path recreated after deletion get its path-derived id back, which the git
  index expects.
- *Index from the branch tip:* it describes what HEAD points at. The base is
  normally the tip; when it lags (the branch moved while unmounted, or git isn't
  idle yet), the next rebase catches up and the index already matches.
- *Path-derived inodes:* a write must keep the inode the kernel already holds,
  so workspace files can't use the snapshots' file inodes (unchanged ones
  share inodes of their own until first changed: see
  [shared inodes](#shared-workspace-inodes-swapped-on-estale)). A per-mount
  counter would change on every remount and invalidate git's index (every file
  re-hashed: 4.4 GB on Chromium); a path hash is stable, so the index written at
  creation keeps matching.
- *Writes go through the daemon.* FUSE passthrough would give changed files
  native speed, but it needs `CAP_SYS_ADMIN`.
- *A workspace's requests never wait on a request thread*
  (`fs::park`; a view's likewise, see Views). A request that would wait is
  parked: queued on the workspace with its reply and run, in order, by a
  thread of the workspace's own, while the request thread serves others.
  It would wait for the workspace's lock, held by a base move, a removal or
  a large change, or for a copy: a whole file to copy up, a directory
  copied on rename. An earlier version let up to half the request threads
  block before parking, so a slow disk or a long base move still held them.
  - Every request runs inline first, even with requests parked: those are
    not answered yet, so overtaking them breaks no order a caller could
    see. Where it would wait for a lock over 5 ms, or copy, it stops before
    changing anything and parks, to run again from the start.
  - The operation decides at the point it would wait; no pre-check can
    disagree with it. So a request that needs no lock (the `.git` file) is
    answered even while the workspace is held.
  - A lock held briefly (by a create, a read) is waited for. Parking on any
    collision queued such requests behind slow ones (a copy-up fetching its
    content), and ran a workspace's creates one at a time under heavy
    reads.
  - Locks taken to read leave a request free to stop. Past a lock taken to
    change, it may have changed something, so a later lock (to read the
    attributes of what it made) waits, briefly.
  - `fsync` goes to 4 sync threads of its own, not the workspace's thread,
    where a disk sync would hold up every request queued behind it. If the
    workspace is held, it parks there like any request rather than hold a
    sync thread other workspaces need, and then syncs there. It syncs
    without the lock: the file, once open, is synced whatever happens to
    its name.
- *Refusing a branch checked out elsewhere*, as `git worktree add` does: two
  checkouts of one branch go stale as soon as one commits.
- *Implicit creation for existing branches only*: a lookup never creates a
  branch, so a typo can't. New branches come from `gitfold branch` or `git branch`.

**Rejected:**

- *Redirects for renamed lower directories* (as overlayfs' `redirect_dir`: a
  marker saying `new/` shows the base's `old/`): every lookup, listing, copy-up,
  rebase and status check would have to follow them, the rebase also moving
  them along with the base, and the marker format would change. Instead a
  renamed directory with lower content is copied into upper first
  (`Workspace::materialize`), up to 10,000 files or 100 MiB (0.23 s for 7,500
  files, 19 MB); above that, `EXDEV`, which `mv` handles by copying but
  `git mv` doesn't. The copies are ordinary upper files, so rebases drop them
  once the rename is committed.
- *Rewriting the marker sets on every change:* quadratic `rm -r` (see above).
- *Diff storage in `~/.local/share`:* orphaned diffs pile up when repositories
  move or are deleted.
- *Passthrough on a second mount point for workspaces:* native write speed, but
  two namespaces instead of one `<mount>/...`; revisit if writes through the
  daemon (e.g. build output) turn out too slow.
- *Rebuilding a directory listing per readdir page:* the kernel pages large
  directories in a few dozen entries; a spark workspace prewarm took 6 s
  (quadratic in a 7.5k-entry directory) versus 0.11-0.16 s with the listing
  built once, cached while paged, and lower entries taken from the tree table
  without a `stat`.

Measured on Chromium: a workspace opens in 0.85 s (registration plus index) and
prewarms in 1.34 s (vs 0.64 s for a snapshot: lookups go through the merged
view and allocate nodes); GNU `find` 0.34 s, warm `rg` 0.41 s and `git status`
1.19 s, all on par with a snapshot (measured before shared inodes turned
kernel opens on: warm `rg` is now 1.0 s). Its node table costs ~67 MB of heap once
prewarmed (~120 bytes per entry), against ~2-11 MB per additional snapshot.

### Shared workspace inodes: swapped on ESTALE

**What:** unless mounted with `--no-share-inodes`, a workspace file unchanged
from its base (lower, not stamped by a rebase, never demoted, no node) has
the inode of its content and path: `1<<63 | 1<<61 | FNV(blob id, path)`, the
same in every workspace and after a remount (`fs/shared.rs`). Its attributes
are the same everywhere (stored size and mode, the constant times, nlink 1);
it has no node, and `forget` ignores it. Lookup, readdirplus and plain
readdir agree on shared or private (`Workspace::shareable`). Non-executable
regular files only; an inode collision keeps the second file private. A new
workspace's index records the shared inodes.

- *The path is in the hash:* with content alone, identical files at two
  paths (empty `__init__.py`s) were one file: `mv a b` did nothing (the
  kernel's rename of an inode onto itself), `cp a b` refused.
- *No executables:* the kernel denies writes to an inode being executed, so
  running a shared binary in one workspace would make an open for writing in
  another fail with `ETXTBSY`, before any request reaches the daemon.

A modifying request on a shared inode is answered `ESTALE`, recording the
task's pid and the inode: an open for writing, a `setattr` other than a
no-op `chown`, and an unlink or rename of its name (the kernel would drop
the inode's link count and set its ctime, which every workspace would see,
inotify watches included). The kernel retries path-based calls once with
`LOOKUP_REVAL` (`retry_estale`: open, truncate, chmod, chown, utimensat,
unlink, rename ...), in the same task; that task's lookup of the name
demotes the path for the rest of the mount (`Workspace::demoted`) and gets
its private inode, where the request proceeds as without sharing (copy-up on
write). An unlink or rename can't ask the inode, only the name: every entry
the kernel looked up has a node but shared files, so a file name without
one is held shared, also after the file stopped being shareable (copied up
by a directory rename or a base move). A rename answers for both names at
once, since the kernel retries only once. After a demotion the kernel is
told to drop the name's entry (from threads of their own: that takes the
directory's lock), so a
readdirplus read as shared before the demotion but delivered after can't put
the shared inode back. As before, writes on a shared inode get `EROFS`,
`link` gets `EPERM`, and `fsync` succeeds.

Kernel opens are on for the whole mount (`FUSE_NO_OPEN_SUPPORT` off: without
opens, a write reaches the inode as WRITE, which has no retry), with
`FOPEN_KEEP_CACHE` on every reply (else each open drops the shared page
cache). `--no-share-inodes` turns them off with the sharing; the hidden
`--kernel-open` then turns them back on, for benchmarks.

**Why:** path-derived inodes give N workspaces of one commit N page-cache
copies; ten Chromium workspaces scanned at once thrash the cache (warm `rg`
22-32 s, against 5.9-7.4 s for ten snapshots with kernel opens and 2.7-3.0 s
without).

Measured on Chromium ([bench/RESULTS.md](bench/RESULTS.md), "shared
workspace inodes"; 10 workspaces of HEAD~1..10, `rg -j12` in all at once):
cold 11.5-12.0 s and warm 5.1-8.0 s, against 32 s and 33 s without sharing
(page cache +6.7-7.4 GB instead of +16.7 GB, the rest evicted), and
10.6 s / 5.9-7.4 s for 10 snapshots with kernel opens. The price is the
opens: one workspace's warm `rg` 1.01-1.06 s against 0.43-0.51 s without
(3 at once 2.36 s against 0.81-0.85 s); `git status` is unaffected (it
doesn't open unchanged files).

*On by default* because gitfold exists to run many workspaces at once, where
the page-cache copies cost far more than the opens. Most of the opens' cost
is the kernel's, not gitfold's handler: an open and a release per file read
cost ~11 µs of the daemon's CPU time. FUSE over io_uring cut it but was
removed (#99). A mount serving one workspace can use `--no-share-inodes`.

**Accepted deviations:**

- `fchmod`, `fchown` (to another group) or `futimens` through a read-only
  descriptor of a shared file get `ESTALE` (an fd-based call is not
  retried); so does reopening one for writing through `/proc/self/fd`.
- A reader that opened a file before it was demoted keeps reading the shared
  content, and an inotify watch on the file itself (not its directory) sees
  no change.
- The same file at the same path in two workspaces is one file to tools
  comparing inodes (`cp ws1/f ws2/f` refuses: "the same file"), and to
  `flock` and `fcntl` locks.
- A workspace created with the other setting of the flag rehashes its
  unchanged files once in `git status` (its index has the other inodes), and
  a demoted path, shared again after a remount, once more.
- A statfs of a shared file answers for the repository's file system.
- A file in a renamed directory keeps showing the shared inode's attributes
  until it is changed or the kernel drops its entry.
- A path once changed (written, removed or renamed) stays private until a
  remount, even if it gets the base's content back.
- The invalidation after a demotion runs on one of four threads; while a
  stalled workspace's parked requests hold the directory locks they wait
  on, the race it closes stays open longer elsewhere. In that window an
  unlink or rename of the name can still reach the shared inode, which other
  workspaces then see as an attribute change.
- The inode table (`Shared::files`) keeps an entry per file and path
  workspaces looked up, for the life of the mount: the kernel's references
  to shared inodes aren't counted.

Base moves need no invalidation: the move's first step copies up an
untouched file the new base changes with its old content, so the shared
inode the kernel holds still shows what the path shows.

### Workspaces follow their branch: invisible rebases

**What:** each workspace has a thread that checks every second whether git is
idle in it and its branch tip differs from its base (`Workspace::sync`). If so,
it moves the base to the tip (`workspace/rebase.rs`) without changing anything
the workspace shows. From base B to tip N, only paths where B's and N's trees
differ are visited (tree ids are content-addressed, so equal subtrees are
skipped), in three steps that each leave a consistent view:

1. *Prepare*, valid under both bases: an untouched file N changes is copied up
   with the mtime it showed; a path absent from the view that N adds gets a
   whiteout; a lower directory N removes or replaces with a file becomes an
   upper directory (opaque over N's file), its files copied up the same way;
   in an opaque directory (one recreated over a deleted one, or renamed with
   lower content) where N has a
   directory, N's entries that upper doesn't have are whited out. These are
   synced before step 2.
2. *Switch*: record stamps for the upper files identical to N's (content and
   mode), persist them, then the new base.
3. *Clean up*, valid under N: drop those upper files (they now show N's file
   with their old mtime and ctime), the whiteouts of paths N doesn't have, and
   the opaque markers step 1 made unnecessary (so the files of a directory
   recreated by a code generator can be dropped once committed).

The same thread also drops upper files written since its last pass that are
identical to the base again (git rewrites unchanged files in `stash`,
`rebase --abort`, `checkout -- .`); it reads and hashes them under the shared
lock and drops those a `stat` under the exclusive lock shows unchanged since
(files changed in the last second wait for a later pass: timestamps move in
coarse ticks, so a write right after the hash could leave the `stat` as it
was).
Only a file whose directories are all real ones in upper is dropped: where a
symlink replaced one, the path leads out of upper, to a file that isn't the
workspace's to remove.
A dropped file's directories go from upper with it once they are empty, and
once per mount so do the empty ones left before, or by files removed in the
workspace since: else upper keeps a skeleton of the tree that every walk of
it pays for (`gitfold list`'s counts). Only a directory that merges with one
of the base's is removed, so it stays in the view, with the times it had
(stamps, as for a dropped file) and a lower directory's size; an opaque one
(it hides the base's entries), one the base lacks (the user made it) and one
with a mode other than 0755 (a `chmod`, or made under another umask) stay.
Then it points `refs/gitfold/<id>` at the base, retrying on every pass until
that succeeds. The daemon also syncs every open workspace when it exits
(`Workspaces::sync_all`), and `gitfold remove` catches a workspace up offline if
its branch moved while unmounted, so its change count is measured against the
tip.

Example: `git commit -am fix` of 3 edited files; within a second the base is
the new commit, the 3 files leave `upper/`, and `stat` shows the same inode,
size, mode, mtime and ctime as before, which is what git just recorded in the
index, so `git status` stays clean by stat alone. After `git reset --soft
HEAD~1`, the files the undone commit changed are copied up with the mtime they
showed (their ctime is the copy's), and `git status` lists them as staged, as in a checkout.

**Why:**

- *Invisible, so timing doesn't matter:* `git commit && git status` (or a test
  run) can start before or after the rebase, or during it (it holds `layers`
  exclusively, so each request sees one side), and sees the same files either
  way. Stat data is preserved because git compares it with the index: a
  changed mtime would make git re-read the file, and the kernel caches
  attributes for a year, so nothing needs invalidating.
- *Only when idle:* during a conflicted merge, `rebase -i` or `bisect`, the
  branch tip is not a state to move to (HEAD is detached or the operation is
  half done); waiting costs nothing, since the view stays correct under the
  current base.
- *Polling:* about a dozen `stat`s and a ref read per workspace per second.
  Latency only decides how long committed files stay in `upper/`.
- *External moves are followed too* (`update-ref` and other
  plumbing; git refuses to move a branch checked out in a worktree): the view stays, and `git status` shows the difference to the new
  tip, as a checkout whose branch moved underneath it does.
- *Upper files are compared by content and mode*, not by git's index: the index
  only says what git last saw, and the comparison only reads files the commit
  changed (`rebase` measured 12 ms with the lock held for a 200-file commit in
  Spark, 62 ms for 2,000 files).

**Rejected:**

- *Git hooks* (`post-commit`, `post-rewrite`, `reference-transaction`): not run
  by plumbing such as `update-ref`, overridden by a user's `core.hooksPath`,
  and fired in the middle of multi-step operations, so the rebase would still
  need the idle check and invisibility; they would only cut the latency.
- *inotify on the admin directory:* the same, without the hook problems, but
  more moving parts than a one-second poll for no visible difference.
- *A visible rebase with kernel cache invalidation:* files' mtimes would return
  to the constant, so a command chained after a commit could see them change
  between two `stat`s, and git would re-read them.
- *An explicit `sync` command for external moves:* following them keeps one
  rule for every branch move, and the view never changes either way.

### Kernel caching does the heavy lifting

**What:** snapshot contents are immutable, and workspaces change only through
the mount or invisibly (rebases), so the kernel may cache everything as long as
it likes, and gitfold avoids every request it can:

- 1-year entry and attribute TTLs for everything, the root and namespace
  directories included (see below);
- negative entries: a lookup of a missing name answers inode 0 with a 1-year
  entry TTL in snapshots and workspaces, so the kernel remembers the absence
  (in the root and namespace directories only for dot names: other names
  can appear later);
- with `--no-share-inodes`, no open/release: `open` replies `ENOSYS` once and
  the kernel stops sending it (`FUSE_NO_OPEN_SUPPORT`); shared inodes need
  them (see [shared inodes](#shared-workspace-inodes-swapped-on-estale)),
  answered with `FOPEN_KEEP_CACHE`;
- no opendir/releasedir (`FUSE_NO_OPENDIR_SUPPORT`); listings stay cached;
- readdirplus;
- `flush` and `access` reply `ENOSYS` so the kernel stops sending them; the
  mount uses `default_permissions`, so the kernel checks file modes itself, and
  by FUSE default only the user who mounted it can access it;
- content loaded lazily on the first read of a file.

**Why:**

- With opens, the kernel sent an open and a release per file even when the
  content was cached: warm `rg` on spark took 177 ms; without, 42 ms (native
  35 ms). Shared workspace inodes pay this by default (Chromium: 1.0 s
  instead of 0.4 s).
- Without opendir, warm Chromium `find` went from 0.84 s to 0.35 s (faster than
  native 0.47 s) and `git status` from 1.60 s to 1.15 s.
- **The root and namespace directories list names created on demand.** With
  `opendir` disabled the kernel caches every listing, theirs included. Earlier
  versions gave them short attribute TTLs (zero for the root, 1 s for
  namespaces) so a changed mtime would drop the cached listing. But with
  `default_permissions` the kernel re-checks permissions on every directory a
  path walks through, refreshing expired attributes: every absolute path
  through the mount cost a `getattr` of the root. Probing 3,558 Spark
  directories for `.ignore`, `.gitignore` and `.git` took 109 ms by absolute
  path vs 12 ms by relative path. Now they have 1-year TTLs too, and when a
  lookup adds a name the daemon tells the kernel to drop their attributes and
  listings (`Notifier::inval_inode`, before replying to that lookup;
  `fs::names`; their new mtime drops a listing that was in flight meanwhile):
  16 ms by absolute path (native 11 ms). A zero entry TTL for their names, as
  an even earlier version had, turned every path walk through `feature/` into a
  lookup (30,469 vs 52).
- **Negative entries:** without them, tools that probe every directory for
  `.gitignore`, `.ignore` or `.git` (`rg` with some versions and options) asked
  the daemon on every run: the probe above sent 35,568 lookups over three runs,
  with negative entries 14,234 (only the first run asks).
- **The mount is read-write** (for workspaces; snapshots report no write bits,
  so the kernel refuses writes there, and `EROFS` covers what it lets through).
  On a writable mount the kernel marks a directory's or file's atime stale
  after reading it, so the next `stat` asks the daemon, which a read-only mount
  skips. Chromium's first `find` after prewarm went from 351 to
  759 ms; prewarm now `stat`s what it read, moving that cost into the
  background (352 ms again). Warm runs are unaffected.
  Why that `stat` stays: the kernel invalidates a directory's attributes after
  every readdir (`fuse_invalidate_atime`, called from fs/fuse/readdir.c; it
  skips only read-only mounts, so `noatime` doesn't help). A cold directory
  therefore costs at least 2 READDIRPLUS requests (the second finds the end of
  the listing) and 1 GETATTR, which, dropped from the walker, only moves to the
  first `git status` (reported from a monorepo of over a million files). The kernel's faster
  paths are out of reach: FUSE passthrough needs `CAP_SYS_ADMIN` (`EPERM`
  otherwise) and FUSE-over-io_uring is off by default (`enable_uring=N`), so
  cutting the number of requests is the lever.

**Rejected:**

- *Loading content in `open()`:* decompressed the blob again on every open even
  though the kernel already had it cached.
- *A content map per open handle:* slower, and a mutex held across decompression
  serialized all reads.

What did **not** matter for cold walks (fresh mount, empty kernel caches; spark
`find` stayed at 220-256 ms): worker thread count (1 to 24), readdirplus vs
plain readdir vs auto, no-opendir, and building the node table up front instead
of decoding trees on demand. The remaining cold cost is per-entry kernel work
(inode and dentry creation, ~8 µs per entry), which led to prewarming.

### Views: rebuilt behind the kernel's back, then told what changed

**What:** a view (`@committed/<branch>`) is a tree git merges: `git
merge-tree --write-tree` folds each member into the view so far, against its
merge base with its parent. git runs in the repository itself (its config,
`includeIf`, attributes, merge drivers; in its work tree's top), with only
its objects redirected (`GIT_OBJECT_DIRECTORY`) into a private bare
repository (`.git/gitfold/.views.git`, made anew at each mount) that borrows
the repository's objects through `objects/info/alternates`;
`.gitattributes` are read from the view so far (`attr.tree`). git is given
every side by commit id, so markers show ids: the branches' tips, and for
the view so far a commit of each fold's tree in the private repository (git
2.44 takes no tree as a side). Names given to git would be resolved by git
meanwhile, racing with the refs and its own shortening;
`.gitfold-conflicts`, which gitfold writes, names the branches. gitfold
reads the merged trees through a second object-database handle on it
(`git::open_private`: `tree_entries`, `object_size` and `read_blob` look
there when the repository hasn't an object). Its only refs are each view's
(and each workspace's live tree, below),
and `git gc --auto` (with `gc.pruneExpire=now`) collects the rest as git
decides. The view is rebuilt when its refs move: a thread per open view
reads its members' refs every
second (the tree of branches again when the config changed, or every 30 s;
for the main branch's view, which workspaces are opened), and if they moved,
builds the view again, swaps it in, waits for the requests served from the
old one (each holds the view's gate, shared, until it has replied), and tells
the kernel which paths changed: `inval_entry` for each name in its
directory, `inval_inode` for the directory's listing and the file's
attributes and pages, only for nodes the kernel holds. Paths keep their
inodes (path-derived, as in workspaces), so the kernel's long TTLs stay and
nothing is re-walked; a path whose kind changed (a file now a directory) gets
a new one. What changed is the difference between the old and the new
merged tree. Times: a file's is when its blob last changed, a directory's when
an entry in it appeared or went; the root keeps its first.

`@live/<branch>` merges the same way, each workspace as it is instead of its
tip: its live tree is `git add -A` and `git write-tree` run in the workspace
(through the mount) on a fresh copy of its index, objects going to the
private repository only (`live`), so every rule of what gets staged is git's.
There is one live tree per workspace, shared by the views it is in (`lives`),
kept by `refs/gitfold/live/<id>` (dropped when the workspace is removed), and
made again once the workspace has been quiet for 2 s after a change, or 10 s
into a burst. A view's thread makes its members' live trees side by side,
four at once at most, with threads of its own (each is mostly git waiting on
the mount; on Chromium one takes ~5 s on a fresh mount, as a cold `git
status`). A view opens with the tips; its first requests wait for the
workspaces.

A view is walked once when it opens, as a snapshot is (the mount's
`--prewarm` mode, threads and walk limit; an `@live` view once it shows its
live trees: before, its requests would queue ahead of the first ones), so
a first `find` or `rg` doesn't pay for the metadata; not when it wakes
(what changed meanwhile, the kernel was told to forget).

A view not accessed for a minute rests: its thread reads nothing until an
access wakes it. Its entries and attributes are cached long, `@live`'s too;
when it rests, the kernel forgets its root's entry, so the next path through
it asks again, and a listing in it always asks gitfold. That lookup wakes it
and is answered at once. No request thread waits for the wake, since git
reads the workspaces through them:

- The requests in the view park on its own threads (`fs::park`), up to 4: a
  view's requests needn't run in order, as nothing in it changes. They wait
  until it is refreshed, at most 5 s after the first of them parked, then
  all see what it last showed. A deadline per request would drain the queue
  one request per 5 s behind a slow wake.
- Reads and readlinks wait only for a swap, not for a wake, and park apart.
  Queued behind the requests waiting for the wake, a read would hold the
  wake up: the wake tells the kernel to drop pages, and the kernel holds the
  page a read fills (a symlink's too) until it is answered.
- Reads still load their content on the request thread: on the loading
  pool, a swap would wait for the pool's backlog.
- Only if no thread for parked requests can start do they run, and wait, on
  the request thread.

Before, a request waited on its request thread, at most half of them at
once, and the others were answered from the stale view. `@live` once cached
its entries for 1 s, so that every access reached gitfold: a warm `rg` on
Chromium then cost 280k lookups (1.4 s vs 0.35 s).

**Why git's merge:** each hand-built copy of git's merge behaviour (renames,
attributes, conflict cases) left the next difference; `merge-tree` is git's
own, and takes ~5 ms per merge on 100k files (it reads only differing
subtrees). It runs in the user's repository because a second repository
imitating it (borrowed config, attributes, label refs) kept differing
(`includeIf`, relative merge-driver paths, branch names clashing with its
refs); only the objects go elsewhere, keeping the user's repository free of
them.

**Why:** the views change without the kernel seeing it, unlike workspaces;
short TTLs would cost a request per access everywhere in a view, for content
that changes rarely. Building is proportional to the branches' changes, not to
the repository (deltas walk only differing subtrees; merge bases are cached
by the two commits). Waiting for the requests in flight: one that read the
old view and replied after the kernel was told would be cached for good.

### Prewarm instead of tricks

**What:** right after opening a snapshot or workspace, the daemon starts a
walker process (`gitfold prewarm-walk`) that walks it through the mount on a thread
pool. A separate process, because a daemon killed with SIGKILL while its own
threads wait on requests to its mount never finishes dying, and every access to
the mount hangs; a separate walker's requests just fail once the daemon is
gone. Walkers keep the mount busy, so the daemon stops its own before
unmounting on a signal, and `gitfold unmount` asks it to (over the control
socket), then stops any left below the mount point. At most `--prewarm-walks`
(2) walks run at once, the others queue: ten agents opening workspaces at once
started ten walks of half the CPUs each. Each walk uses 4 threads by default
(`--prewarm-threads`): its requests are served by the daemon, where more only
queue (reported: under 20 µs per request with up to 4 in flight, several times
that with 8-16). A walk already running or queued for the same path isn't added; a
removal drops its queued walk (and restarts it if refused); stopping for an
unmount stops every walk and starts none until the unmount, keeping them and
those of what opens meanwhile; if it fails, `gitfold unmount` lets them start
again. If `gitfold unmount` is interrupted in between, the daemon resumes by
itself once still mounted 60 s later (a lease, ended by a newer stop; the mount
point must still have the device it had, so neither a detached mount nor a
new one at the same path counts); a
walker killed from outside with SIGTERM (what `gitfold unmount` sends, for
daemons without the request) only drops the queue. A workspace's own mode, if
set (`branch.<name>.gitfoldPrewarm`, git config, so it stays with the branch),
overrides `--prewarm`, except `--prewarm none`, which turns prewarm off for the
whole mount. `gitfold prewarm <branch> <mode>` sets it and asks the daemon
(control socket) to apply it to the workspace if open: walk it now, or stop its
walk. `meta` (default) lists every directory and stats it afterwards
(see the read-write mount note under
[caching](#kernel-caching-does-the-heavy-lifting)); `content` also reads and
stats every file.

After a walk of a snapshot or workspace ends, the daemon fills its untracked
cache (`git/untracked.rs`): it runs `git -c core.untrackedCache=true status
--untracked-files=normal` there on a copy of the index (`GIT_INDEX_FILE`), and
puts the copy in place if git changed it and nobody changed the index meanwhile,
by an atomic exchange (`renameat2`) checked afterwards, not under
`index.lock`. git takes that lock as a command starts and fails at once if it
is taken; the fill is a git nobody started, so, as git asks of background
tools (`--no-optional-locks`), it never holds the lock, and needs no
coordination with the git gitfold runs itself (`branch --from`'s merge,
`parent --update`'s rebase). Accepted: a git that reads the index within the
exchange's few syscalls, just after another wrote it, reads the fill's, and
may write back what that lacks (a change just staged); under `index.lock` it
would instead fail a git started in that instant, which stopped a `git
merge` and could stop a rebase half-way (where the file system can't
exchange, NFS, nothing is filled). git stamps the cache with the work tree's
path, and warns ("untracked cache is disabled on this system or location")
under any other: so each snapshot name has its own registration and index
(`gitfold-@<rev>`), and git drops the cache when a fork copies an index or a
workspace's mount point changed. git runs in the walk's slot as a child of
the daemon, so stopping walks stops it and removals don't count it as a user;
a removal waits for the fill it stopped before deleting the admin directory
(`prewarm::hold_fills`). Not with `core.untrackedCache=false` (git would drop
the cache), with `core.fsmonitor` set (the fill runs git without the monitor,
whose token the written index would lose), nor where nothing is walked
(`--prewarm none`). Two costs are
accepted. A workspace index gone stale (stat data unlike the mount's) makes
git re-hash the files whose stat changed, reading their content even after a
`meta` walk (about 30 s on Chromium, in the background); the index git writes
then serves every later scan. And `gitfold unmount`, when it stops walkers
itself (`stop_below`), finds only walkers, not a fill's git, which then ends
by itself.

**Why the untracked cache:** most of a warm `git status` is listing every
directory for untracked files, not the `lstat`s (the kernel answers those). With
the cache, git lists only directories whose mtime changed. Claude Code's scan
after every Bash command (`--no-optional-locks status`, fsmonitor off) uses a
cache it finds in the index (`core.untrackedCache` defaults to `keep`) but never
writes the index, so it can't fill one; nor can it refresh stat data that went
stale (a workspace created with the other `--share-inodes` setting re-hashed
every file on each scan: 15 s on Chromium, which Claude Code kills after
about 2 s). A snapshot's index is written anew at every open. Chromium (512k
files), Claude Code's scan, cold / warm: 2.5 s / 0.8 s before, 1.0 s / 0.37 s
with the cache; the fill takes 1.2 s after a snapshot's walk. A copy, not the
index itself: `git status` holds `index.lock` for its whole run, and a git
command in the workspace meanwhile would fail on it.

**Measured and set aside** (issue #87, items 9-10; Chromium, cold / warm, with
the untracked cache):

- *A virtual, assume-valid `.git` for snapshots:* every entry `CE_VALID`, so git
  skips the `lstat`s: 0.8 s / 0.37 s, no gain warm. A virtual admin directory
  would also lose what the registration gives (`git worktree list`, the commit
  kept from `gc`, writes such as `FETCH_HEAD`), and git reads no config there.
  The flag alone would be one bit in the index gitfold writes.
- *Serving git's fsmonitor protocol for workspaces:* a hook that always answered
  "nothing changed" gave 0.31 s / 0.29 s, but only to git run without Claude
  Code's `-c core.fsmonitor=`. It would need a complete change log per
  workspace: one missed change, and `git status` hides an edit. git 2.54 has no
  fsmonitor daemon on Linux, so `core.fsmonitor=true` there is a hook-less
  fallback that costs every repository, native ones too (0.50 s against 0.38 s
  on a Chromium workspace): not something to override per worktree.

**Why:** listing every directory makes the kernel create every inode and
dentry. That matters most for `git status`, which `lstat`s every index entry
before it reads any directory, so readdirplus can't help it and each entry would
otherwise cost a separate lookup. The parallel walk takes 0.64 s for a Chromium
snapshot (0.39 s before the stat was added) and 1.34 s for a workspace; before
prewarm, a cold serial `find` on a fresh mount took 2.75 s. Content
prewarm takes 2.6-3.8 s for Chromium (24 vs 8 threads), after which the first
`rg` takes 0.5 s instead of 2.9 s (measured with opens off; with kernel opens,
the default since shared inodes, add ~0.6 s). It costs page cache equal to the tree size,
so it is opt-in.

**Rejected:** *answering searches with `git grep`.* The idea was to detect a
bulk reader (FUSE requests carry the caller's pid, so `/proc/<pid>/cmdline`
gives the grep invocation), run `git grep` underneath, and only expose matching
files to that process. The filesystem can only shape what grep sees, not what it
prints: hiding non-matching files silently changes the output of `grep -c`
(which prints `file:0`), `-v`, `-L`, `find` predicates and pipelines, and grep
and `git grep` differ in regex dialect. Wrong search results are the worst
failure mode for an agent. It also wouldn't be faster: `git grep` on spark took
250 ms, versus 104 ms for Claude Code's grep on a native checkout. Prewarming
gets the speed with no correctness risk.

### Memory hygiene

**What and why:**

- *Content cache, 64 MB idle, 128 MB being read.* Reads arrive per inode, in
  chunks; the cache only has to span the chunks of files being read now,
  because the page cache holds content afterwards. Past 64 MB, files not read
  for 2 s go, least recently read first, down to 32 MB; files read since go
  only once together they pass 128 MB, down to 64 MB. The file just loaded
  doesn't count, and files a reply is being sent from stay. So the cache holds
  up to about 128 MB during a long scan (memory figures in bench/RESULTS.md
  before 2026-12 had it emptied at 64 MB), and files being read that add up to
  more than that (three of 70 MB, or one of 200 MB read while other files
  load) can still be evicted between their chunks. Clearing everything at
  64 MB, as earlier versions did, made two large files read at once evict each
  other on every chunk, each chunk decompressing its whole blob again. Recency
  is the only signal: with no file handles, whether reads covered a file can't
  be told reliably (readahead's chunks come out of order, a zip is read from
  its end, inodes of one file share its entry). Files are kept in read order,
  so eviction stops at the first file still being read, costing what it frees
  and the files held by replies it steps past; sorting the cache on each load,
  under its lock, would stall every reader during a scan. Concurrent first
  reads of a file share one load; their replies wait for it, not their
  threads, and run where the load ends (reads in views excepted, below).
- *Large files decompress off the request threads.* An uncached file of
  16 KiB or more loads on a pool of one thread per CPU, which then replies;
  the request thread moves on to the next request. Smaller files, most of a
  scan (Chromium averages 8 KB), load on the request thread: waking a pool
  thread for each made a first `rg` 30% slower than this threshold did (and
  6% slower than no pool at all). The daemon therefore needs few request
  threads: 6 by default, not one per CPU. More contend on the kernel's
  request queue, one lock per mount; on 24 CPUs, 6 served a first `rg` over
  Chromium as fast as 24 did (in a view too, below), three at once 3% faster,
  three warm ones about 10% faster, and a single warm one 4% slower
  (bench/RESULTS.md, 2026-12-13). Reads in views still load on the request
  thread: a read holds its view's gate until it replies, and a swap waits for
  the gate's readers, so view reads queued on the pool would make a swap wait
  out the pool's backlog, with the view's other requests held behind it (the
  lock is fair). A view read that finds its file loading runs the load itself
  if it is still queued (the queued job then finds it done), or waits on its
  thread for one already running: the file still loads once.
- *No gitoxide caches.* gitoxide's delta-base cache (96 MB per thread by default,
  with 24 FUSE threads at the time) plus a 32 MB per-thread object cache that an earlier gitfold
  version enabled cost ~1.9 GB of heap on Chromium without making reads faster:
  trees are decoded once and content is cached by the kernel. With both off,
  raw decompression even got faster (5.5 to 6.6 GB/s). gitfold opens the
  repository with `core.deltaBaseCacheLimit=0` and sets the object cache to 0
  (which is gitoxide's default anyway).
- *Room for new packs.* gitoxide sizes the object database's pack index table
  once, at open (by default the packs on disk then, plus 10%, at least 32), and
  never grows it. On a mount that lived through days of fetches and repacks,
  lookups of objects in new packs then failed with "too few index slots"
  (reported from a monorepo, after its pack count had grown by half) until a remount. gitfold
  opens it with at least 16,384 slots (~110 bytes each, ~2 MB; slots of
  deleted packs are reused).
  Two open gitoxide issues in the same area, reported from the monorepo and not
  reproduced here:
  [#3179](https://github.com/GitoxideLabs/gitoxide/issues/3179) (a long-lived
  handle refreshing during a concurrent repack can panic or miss a pack) and
  [#2878](https://github.com/GitoxideLabs/gitoxide/issues/2878) (every lookup
  miss rescans the pack directory, even with `RefreshMode::Never`, which
  gitfold doesn't set anyway).
- *glibc.* After large frees, glibc raises its mmap threshold dynamically, after
  which large blob buffers come from heap arenas that are never returned to the
  OS (904 MB of heap after one pass over Chromium, vs 296-385 MB with a fixed
  threshold). gitfold pins
  `M_MMAP_THRESHOLD` to 128 KiB, calls `malloc_trim` after creating a snapshot,
  and an idle trimmer thread drops the content cache and trims once reads stop.

### Partial clones: fetching what a load misses

**What:** in a partial clone (`blob:none`, `tree:0`) gitoxide finds no lazy
fetch; a tree load (`Store::load_tree_local`) tries every child, collects what
is missing and fails with `git::Missing` listing all of it, without storing
anything incomplete. `Store::load_tree` goes through `promisor::load_tree`,
which fetches the list from the promisor remote and loads again, in rounds (a
fetched tree can reveal more). So every load fetches: snapshot and workspace
opens, a workspace's base following its branch, status for `remove` and `list`.
Opens load before taking their creation lock (a snapshot its commit tree, a
workspace its tip and stored base, after the cheap refusals), so a slow fetch
doesn't hold up other opens; a failed open leaves no state. Fetches take a lock
per root tree: opens of the same commit wait for one fetch, others fetch in
parallel. No fetch runs on a request thread: a lookup that would open something
goes to one of 16 open threads (`fs::opens`), which fetch where they load.

**Why** (from a fork running it for weeks on a `blob:none` monorepo of over a
million files, reported): without it a workspace on a fetched branch failed to
open (`EIO`), as did `remove` of it; over a tenth of the head tree's blobs were
missing, and a plain
`git fetch` of a branch brought none of its changed files' blobs.

- **The fetch is git's own lazy fetch** (promisor-remote.c): `git -c
  fetch.negotiationAlgorithm=noop fetch <remote> --no-tags
  --no-write-fetch-head --recurse-submodules=no --filter=blob:none --stdin`,
  ids on stdin. `blob:none` whatever the clone's filter: a wanted tree comes
  with all its trees, a wanted blob despite the filter, so a `tree:0` clone
  opens in two rounds, not one per tree level. It updates no refs; each fetch
  writes its own pack.
- **Stopped on a stall, not on a total time:** a fork's first version capped a
  fetch at 300 s; a multi-GB download never finished, and restarted after every
  backoff. Now any stderr output (`--progress`) counts as progress; 120 s
  without it stops the fetch: SIGTERM to its process group (git removes its
  lock files), then SIGKILL, so ssh, index-pack or pack-objects don't linger
  holding the pipe. No prompts (`GIT_TERMINAL_PROMPT=0`), messages untranslated
  (`LC_ALL=C`, for the error's `fatal:` line), trace variables removed (a
  system-wide trace logged every fetch).
- **Backoff:** a tree whose fetch failed is refused for 30 s, checked before
  loading (the sync thread retries every second), lifted as soon as what it
  missed is there. The refusal is logged at debug level, the failure once. If
  every remote refused the objects (`not our ref`, or `does not allow request
  for unadvertised object`: the server doesn't serve objects by id, or they
  are gone), it is 10 min: retrying every 30 s only repeats it. A refused
  fetch's error names `uploadpack.allowAnySHA1InWant`.
- **The remotes** are git's: those with `promisor` (alone, or `= true`) or a
  `partialclonefilter`, in config file order (gitoxide's remote list is sorted
  by name, so the config sections are walked), the one `extensions.partialClone`
  names last (and only with `repositoryformatversion = 1`), as git moves it to
  the end. As in git, each is asked for what the ones before didn't bring
  (checked after one pack rescan, not one per object), so a wrong or
  unreachable first remote doesn't fail the open. Read once per mount.
- **Disk space:** no fetch starts with under 1 GiB free in the objects
  directory. A fetch is bounded by the commit's missing objects, but on a large
  repository that is tens of thousands; the fork's notes record a fetch without
  a want list pulling a pack of tens of GB.
- **Finding what is missing doesn't rescan packs per miss.** gitoxide rescans
  the pack directory, under a store-wide lock, whenever an object isn't found,
  and a partial clone's walk misses once per absent blob: 60k missing blobs
  with 41 packs took 19.3 s to find. The walk uses handles with refresh off
  (`git::with_repo_no_refresh`), after one explicit refresh (`refresh_packs`,
  so a fetch's new pack is seen): 1.3 s. A missing object is one lookup
  (`try_find_header`, `try_find_object`; `has_object` for a blob whose size
  is kept on disk, `git::sizes`). Every fetch adds a pack; the object
  database's slot table is sized for many ([memory hygiene](#memory-hygiene)).
- **The fetch's process group:** the daemon (no terminal) runs it in its own
  group, so a stall stops ssh and index-pack with it; from a terminal (`gitfold
  list`, `remove`) it stays in the foreground group, so ssh can ask for a
  passphrase; without one, nothing may ask either (`GIT_ASKPASS=true`,
  `SSH_ASKPASS_REQUIRE=never`: a desktop's ssh-askpass would block it until the
  stall limit). `--no-auto-maintenance`: a `gc --auto` repack would otherwise
  run inside the stall window, silently, and be killed. A fetch whose stderr a
  helper keeps open is still seen to end, and once git exits (normally or
  stopped), what it left in its group still holding stderr gets SIGTERM, so no
  reader thread is stranded (a helper that let go of stderr, like a credential
  cache daemon, is meant to outlive git). Git is reaped only after that (its exit is seen with `waitid`
  and `WNOWAIT`): until then its id, which names the group, can't be reused.
  At unmount bases move to their tip only if it is here: a hanging remote must
  not hold up the unmount (the next mount, or `remove`, catches up). An empty
  list is never fetched: `git fetch` would fall back to the remote's refspecs,
  everything (the fork's notes: tens of millions of objects, tens of GB).
- **Signals reach what the daemon starts.** The daemon used to block
  SIGINT/SIGTERM/SIGHUP for a `sigwait` thread; the mask survives exec (Rust's
  `Command` doesn't reset it), so git and everything under it never received
  SIGTERM (blocked, pending) and only the SIGKILL 2 s later worked. A handler that writes to a pipe
  replaces it: handlers reset at exec.
- **Opens don't take request threads.** An open can take minutes when it
  fetches, and seconds without (writing an index, running `git merge-tree`,
  waiting for a fork's readers). The daemon has few request threads (6 by
  default): opens of commits being fetched (agents starting on new branches at
  once) could take all of them, and the whole mount, reads in open snapshots
  included, stopped answering. A lookup resolves a name on the request thread
  as far as it can without opening anything (`Workspaces::resolve` without
  `open`), answering there for names open already, namespaces, probes
  (`.git`, `.ignore`) and names outside `@` of no ref (a resting view is woken and
  waited for there, counted, as any request in it is). Where it would open (a
  branch's workspace, an `@` rev's snapshot, a view), `resolve` returns
  `WOULD_OPEN`, and the lookup goes with its reply to an open thread
  (`fs::opens`), which resolves it again, opening. One decision point: no
  pre-check can disagree with `resolve` when refs change. Up to 16 opens run
  at once; the others queue, holding only their replies, while their callers
  (the processes opening) wait in the kernel. Lookups of a name being opened
  wait for that open, then queue again, each on its own: cheap if it
  succeeded; if it failed, each reruns it at once, meeting its failure (a
  failed fetch's backoff) or waiting out a fork's readers beside the others,
  not after them. The open threads are threads of their own, not a rayon
  pool: an open loads trees with `par_iter` holding `Workspaces::creating`,
  and a pool thread waiting there could take up another open, which waits
  for that lock. No load under a creation lock fetches: a workspace that
  needs its tip (a new one's base, or an index written anew) finds it loaded
  under the lock, or drops the lock, loads it and looks again (the branch
  moved since `preload`); a view is built before taking its lock, and a build
  for a view opened meanwhile is dropped; namespace directories have a lock
  of their own. Unmounting doesn't wait for a fetch: an open thread opens
  nothing once unmounting started (`EIO`), and a snapshot or workspace open,
  or a view's registration, takes the guard unmounting waits for
  (`Workspaces::writing`) only after its loads. A view's build writes in the
  views' private repository unguarded, as their watches do. The sync thread,
  `list` and `remove` fetch where they run: none is a request thread.
**Rejected:** fetching per object as reads need it (one fetch per file; the
fork's notes: the store needs every blob's size anyway); a global fetch lock (a
slow fetch stalled every open, reads included); a total time limit (above);
fetching on the request thread that opens (above); lookups run with fetching
off, failing for want of a fetch and rerun by 4 fetch threads (#89: more
machinery, and an open's other slow steps stayed on the request threads);
uncapped open threads (a thread per commit opened at once).

### Forks: commands on a workspace's stored state

**What:** `gitfold branch --with-changes` (a fork) copies a workspace through
its state directory (`.git/gitfold/<id>/`: base, upper, markers, times) and its
registration's index, never through the mount, so it costs what the
workspace's changes weigh, not its tree. It follows a contract later commands
on the stored state can share:

- **Unmounted:** the command takes the repository lock (`lock`) and works
  on the state directory itself (`cli::local_or_daemon`).
- **Mounted:** it sends a control request; each feature has its own verb, so a
  daemon that doesn't know it refuses it ("older gitfold") instead of
  guessing. Requests that may take long, and `list`, which must not wait
  (`Request::own_thread`), are answered on threads of their own, the others
  in turn on one: `stop-prewarm` never waits behind a copy, nor `list` behind
  a removal. Each request is read on a thread of its own (up to 64 at once;
  past that the loop reads one itself), so a client slow to send holds up no
  other, and has 5 s in all to send it.
- **In the daemon:** the branches are marked busy (`Workspaces::mark_busy`)
  while `creating` is held only to decide, so other workspaces open as usual.
  Readers (a fork's source) share a mark; removals, checks and a fork's target
  take it exclusively. Opening a branch waits for its readers (up to 30 s,
  never holding `creating`: a fork reading its source may need it) and is
  refused (`EBUSY`) while it is marked exclusively; readers arriving back to
  back can hold an open off until then. Unmount waits for the long requests in
  progress (`close_requests`, up to 60 s: one stuck in a fetch doesn't keep the
  daemon alive). An open workspace is copied under its `layers` write lock,
  which every change through the mount takes (shared or exclusive), so a copy
  never sees a write half-done; reads of that workspace wait too.
- **git's own writes** (the index, refs) don't go through the mount: a fork
  resolves the source's tip before and after its copy and refuses if it moved,
  and refuses a workspace with a git operation in progress, checked again
  under the lock (a `git stash` started meanwhile holds `index.lock` while it
  waits there). With `core.splitIndex`, the shared index files are linked too.
- **New state** is made in a dot directory (skipped by `list`) and renamed into
  place, and the fork's branch is created last (`update-ref` with an empty old
  value): nothing sees it half-made.

**Rejected:** a separate `fork` command (a fork is a branch created with
something more; one command keeps the naming and checks in one place); holding
`creating` across a whole fork (every other workspace's open waited for a copy
of gigabytes).

### Overlaps: reads from Claude Code's hook, writes from stored state

**What:** `gitfold overlaps` compares what a workspace touched with what a target
changed since the two diverged (`git diff <base>...<target>`, plus a target
workspace's uncommitted changes). Writes are the workspace's commits since it
diverged from the target and its stored uncommitted changes. Reads, with
tracking on, are what Claude Code's `PreToolUse` hook (`gitfold track-reads
--claude-hook`) reports: its Read tool's file, and the files simple viewers in
its Bash commands show (`shell::files_read`); the daemon appends each path to
`.git/gitfold/<id>/reads` (a `record-reads` control request; NUL-terminated,
once per path; a partial last path, from a crash or an append in progress, is
dropped). Before the tool runs: after it, the hook's `cwd` is the directory
the command left, and its own `cd` would count twice.

**Why:**

- **Off by default, per workspace:** `R` lines are for several agents on one
  repository; recording is cheap (an append per reported read, and the hook
  reports either way). The hook runs async before the tool: a read is
  recorded a few milliseconds after the call starts, so an `overlaps` at that
  very moment can miss it. The mount's `--track-reads` is the default; a branch's `gitfoldTrackReads`
  wins either way, like its prewarm mode, and `gitfold track-reads` applies
  it to an open workspace (a control request).
- **Not from the filesystem.** It sees a process and a file, not whether
  anyone looked at it. Tried and measured (2026-11-14):
  - All reads but searches': builds, test runs and `tar` read hundreds of
    files no one looked at (a `cargo build`: 59 in 0.01 s), and bulk readers
    are an open list (indexers, formatters, linters, `fd | xargs`).
  - Rates or counts per process: a slow build and a script reading 20 files
    at once defeat any threshold; `make` spreads a build over one `cc1` per
    source; process groups are shared by the harness, its searches and its
    commands.
  - Only listed readers (harnesses, viewers, editors): a listed program also
    reads in bulk in its own process (a harness indexing the tree, an IDE,
    `xargs wc -l`), and no rule about processes tells its deliberate reads
    from those.
  - The kernel's cache: the daemon sees only a file's first read, so a file
    a search read first is unseen when the agent reads it. Seeing every open
    costs a round trip each (a warm whole-tree search on Chromium 1.0 s
    instead of 0.4 s, [bench/RESULTS.md](bench/RESULTS.md), "shared
    workspace inodes"). Shared inodes now pay it by default, but opens
    aren't used to record reads (not explored); evicting after a search
    costs the same on every later search;
    inotify `IN_ACCESS` doesn't say who read, fanotify tells only root.

  The harness alone knows what it showed the model. Other harnesses get `W`
  lines only, until they can report their reads.
- **Bash commands parsed, not only the Read tool:** Claude Code's hooks name
  no files a command read (only Read's `file_path`), so the hook parses the
  command, with `rable` (bash's grammar, validated against bash). Measured
  over the Claude Code transcripts of this project's development
  (`bench/transcript-reads.py`, 2026-11-14): of 4,182 deliberate reads,
  248 were Read tool calls and 3,934 files shown by viewers in Bash
  (`sed -n` most); the Grep tool ran 4 times against 3,769 Bash searches.
  The Read tool alone would miss 94% of them. Programs other than
  viewers reading repository files were a handful (`awk`, `diff`). Among
  commands with a viewer, the walk's constructs are common: loops 1,005,
  heredocs 866, `<` 826, `if` 570, `$(...)` 501, subshells and `<(...)` 190
  each. `pushd`/`popd`, `cd -P`/`-L` and `builtin cd` appeared in none
  (handled anyway, to the shell's rules).
- **One command for reads, writes and other workspaces:** a target that is a
  workspace brings its uncommitted changes, so comparing two workspaces is
  `--against <BRANCH>`, and every workspace `--against-workspaces`. A path
  matches through directories too (one workspace replaced `d` with a file,
  another changed `d/x`).
- **An `R` line is dropped where a `W` line names the same path and target**
  (unless `--reads`): a file the agent read and then changed is a `W`.
- **The default target is `origin/HEAD`** (else `main`), not the branch's
  upstream: after `git push -u` that is the branch's own remote branch, which
  its work is ahead of, so nothing would ever overlap. A target that is also a
  branch is diffed as `refs/heads/<name>` (git would prefer a tag of that
  name).

**Rejected:** separate commands for stale reads and for workspaces changing
the same paths (`stale`, `overlaps`), each a case of this one; reads from the
filesystem, in each of the forms above; parsing every Bash command for the
files it reads (pipelines, scripts and builds can't be told: simple viewers
only); a hand-written shell lexer for those (heredocs, `$((...))`, subshells
and loops each broke it; `rable` parses as bash does, for 3 crates); the Read
tool only (94% of reads missed, above); line-level conflicts in `overlaps`
(`git merge-tree` already says, for a merge someone actually asks about).

### The task folder: a virtual link to plain files

**What:** every workspace root shows a virtual symlink, `.task`
(`gitfold.taskDir`), to `.git/gitfold/.tasks/<id>/` (`gitfold.tasksDir/<id>/`),
served like the virtual `.git` file: a reserved local id (`TASKLINK_LOCAL`), no
node, not removable or renamable.

**Why:**

- **Outside the state directory,** so `remove` and branch deletion keep it:
  what a task produced besides code (specs, handoffs, notes) is worth more
  than its scratch files, and a branch of the same name finds it again.
- **Plain files, not part of the workspace view:** the view is cached by the
  kernel for a year (it changes only through the mount), so files written
  straight into the folder, by an orchestrator or in someone's notes, would
  stay unseen; behind a link they are ordinary files, seen at once, written at
  disk speed and watchable with inotify. Rebases, copy-up, whiteouts and the
  status walk never meet them.
- **Git doesn't follow symlinks:** `git clean -fdx` can't empty the folder
  (removing the link fails; it warns), and only the link needs an
  `info/exclude` entry. `git stash --all` fails on the link instead (a
  known limitation; `git stash -u` doesn't touch ignored files).
- **Turned off where the base tracks the name, or upper has it:** the link
  would hide those files; the name is configurable instead.

**Rejected:** a directory inside the workspace view, its paths mapped to the
folder (the first version): stale under the kernel's caching for files written
outside the mount, emptied by `git clean -fdx`, and entangled with rebases
and copy-up; a sandbox allowing writes only below the working directory was
its argument, but committing already needs writes to `.git`, where the folder
is by default. Keeping the folder in the state directory (lost with `remove`).

### Messages: files in the task folder, delivered by hooks

**What:** an inbox is a directory of the task folder; a message is one file
(headers, an empty line, a body), renamed into place by its sender and taken
by renaming it to a dot name, so each goes to one reader. `gitfold watch` is
the general primitive (inotify on a task folder's directory); `inbox` is the
convention built on it. Nothing goes through the daemon: it all works
unmounted, and anything can read or write the files.

**Why:**

- **Files, not a service:** orchestrators that already have mail (Gas Town's
  is in a SQL database) can ignore it, or write and read the same files
  without gitfold. The format is documented in docs/reference.md as an interface.
- **Delivery by hooks, not polling:** an agent told to check its inbox spends
  tokens on every empty check. Claude Code hooks inject messages when a
  prompt is sent and after each tool call (as Gas Town does on
  `UserPromptSubmit`), and an `asyncRewake` hook on `Stop`, waiting on the
  inbox, wakes an idle session when one arrives; a lock (`.waiting`) keeps
  one such waiter per inbox, since every `Stop` starts one, and the waiter
  ends when its session (its parent) does. The `PostToolUse` hook ignores a
  subagent's tool calls: what it injects there wouldn't reach the session.
  Harnesses without hooks get `inbox --wait`, a blocking command.
- **Taken, then deleted once printed:** a reader that dies between leaves
  `.taken-<pid>-<name>`, which the next reader puts back; a watch whose
  directory is deleted or moved, or whose events overflowed, is made again
  and everything listed.
- **A generic watch:** directories other than the inbox (`reviews/`, a task
  folder where a handoff appears) serve uses we don't foresee; the inbox is a default with a
  name (`gitfold.inbox`), not a special case in the folder.

**Rejected:** typing messages into the agent's terminal (Gas Town's `gt
nudge` drives tmux): tied to tmux and to how each harness reads input;
`asyncRewake` does it inside the harness. Messages through the daemon's socket
(would need it mounted, and a protocol instead of files).

### Branches built on branches: git does the moves

**What:** a branch's parent is a setting in its git config
(`branch.<b>.gitfoldParent`, a full ref; `gitfoldFollow`), read and checked
by `src/tree.rs`: names resolve as git takes them, the root has no parent,
and a new parent that would make a cycle is refused, checked and written
under one lock. Its own commits start at `refs/gitfold-base/<branch>`;
without that ref (a parent set by hand, a renamed branch), at git's fork
point of the parent, else their merge base. A move (`src/follow.rs`) rebases
them with `git rebase` itself, on a detached HEAD in a temporary worktree
(`gitfold-moves/`) that checks out only the top-level files, with a sparse
index. The branch then goes to the result: by `update-ref` without a
workspace; in its workspace, through the mount, by `git rebase --autostash
--onto <new> <tip>`, which replays nothing and carries the uncommitted work
along (work that would conflict, `git merge-tree` of `git stash create` onto
the new tip, stops it first). A record written before the rebase
(`gitfoldMoving`) lets the next move finish or drop one cut short; a
conflict is recorded against the parent's tip (`gitfoldConflict`). A landing
is git's answer: the parent's commits in the target's history (`git
merge-base --is-ancestor`), else merging them into the target changes nothing
(`git merge-tree`: a squash or rebase merge; a guess, since the target could
make the same change itself).

`branch --from A --from B` starts the branch at A and runs `git merge B` in
its workspace, through the mount (mounted again with the options of its last
mount, `gitfold.mountpoint` and `gitfold.mountOptions`), so the merge, its
conflicts and its messages are git's.

**Why:** git's rebase and merge already do what users expect (commits
already applied skipped by patch id, empty ones dropped, authors kept,
hooks run, strategies, octopus merges); each hand-built copy of git's
behaviour left the next difference (see [views](#views-rebuilt-behind-the-kernels-back-then-told-what-changed)). The temporary worktree's cost
doesn't grow with the tree: a monorepo's million-plus files aren't written. A
workspace's files change through the mount, so the kernel sees every
change, and its index stays git's. The parent isn't git's upstream, which
`git push -u` overwrites.

**Rejected:** `git replay` (no worktree needed, but experimental, and in
git 2.49 it keeps commits that become empty and skips none by patch id);
sharing uncommitted work between branches (earlier designs with layers,
patches and filters): nothing writes into another branch's unfinished work,
so committed work is shared through parents, and the rest is only read
(workspaces, views).

### Following: one policy, at safe moments

**What:** a branch that follows its parent takes the parent's new commits by
itself (`src/cli/tree.rs` `follow_once`, which moves it as `gitfold parent
--update` does, `src/follow.rs`). It runs at an agent's turn start (the
`UserPromptSubmit` hook, `parent --claude-hook user-prompt-submit`, whose
output becomes the agent's context), and in the daemon (`src/daemon/follow.rs`):
every second it walks the tree, each branch before its children, and moves a
branch whose workspace has no agent present and was idle for a few seconds
(no writes through the mount, `Workspace::writes`; no git operation under
way), or a branch without a workspace once its parent moved. An agent is
present while a file of its own in the workspace's state is younger than 30
minutes (`src/state/agents.rs`): the session and tool-call hooks refresh it,
session end and a subagent's stop remove it.

**Why:**

- **One policy:** the daemon runs `gitfold parent B --update --auto`
  (hidden), the same `follow_once` as the turn start: a conflict recorded
  against the parent's tip isn't retried, pushed commits are never moved, the
  repository is never mounted again. Two policies (the daemon's checks and
  `--update`'s) drifted in review on each of these.
- **A child process, not a thread:** the move runs git in the workspace
  through the daemon's own mount. In a child, the daemon holds nothing FUSE
  requests need meanwhile, and a git that hangs is killed with its process
  group after ten minutes, its state left as git leaves it. It is
  `/proc/self/exe`, which an upgrade in place leaves.
- **Presence is current:** a workspace that once had an agent was treated as
  agent-driven forever; the timeout covers sessions that die without ending.
  One file per session or subagent, so a subagent's stop leaves its session.
- **Told once:** a pause is said in full once per session (`told/<session>`),
  then as a one-line reminder each turn; moves the daemon made are said at
  the next turn start (`followed`).

### Conflict notices: told at the commit, pairwise, to everyone involved

**What:** a workspace's new commits are checked for new conflicts with the
work they meet, and those involved are told (`src/fs/views/notices.rs`):

1. *Trigger:* the sync thread (`Workspace::sync`) sees the branch move from
   its base to its tip; a move of its own (not gitfold's: no
   `gitfoldMoving`, `refs/gitfold-base/<branch>` unchanged; not at the
   first sync) goes to one thread per mount, as one step.
2. *Own paths:* what the step's commits after `follow::own_base` change
   (`git log --no-renames`), commits already on a remote left out (a pull;
   a branch's own remote branch counts as its own: pushed right after
   committing).
3. *Related:* the workspaces in the view of the branch it lands in
   (`Tree::lands_in`: its parent, or the root for a branch without one).
4. *Prefilter:* their stored uncommitted changes (`StateDir::may_change`)
   or their commits since the merge base touch an own path.
5. *Merges:* git merges the new tip, and the tip before, with each as it
   is (`Private::conflicts`, `Lives`); conflicts only after are new, with
   committed work where the merge with its tip has them too.
6. *Told:* both sides and the workspace of the branch they land in, one
   message each, the same words (`from: gitfold`), with a hint: the
   uncommitted side, else a following child, else the committer; unless a
   branch says not (`gitfoldConflictNotices`, `gitfold.conflictNotices`).

**Why:**

- **At the commit, where gitfold already sees it:** the sync thread
  polls the tip every second anyway; a second poller would read the same
  refs. The checks run on another thread: a live tree is git reading a
  workspace through the mount (2-5 s on Chromium), and the sync thread
  must go on moving bases. Commits are the moments work is offered to
  others; live edits change every few seconds and `@live` shows them.
- **Pairwise, not the views:** `@committed` has no uncommitted work, and in
  `@live` both sides' uncommitted edits already conflict before the commit:
  nothing changes when it lands. The views fold members in turn, so a
  conflict's first side is "the view so far" (`a+b`), not a branch. A view
  is computed only while someone reads it, and rests. The pairwise merge is
  the same git merge, a few ms each, with exact sides; live trees are made
  only for workspaces whose stored uncommitted changes meet the step's.
- **New by difference, not by memory:** a conflict is new if the merge
  with the tip before the step didn't have it. Nothing is stored: a
  remount, a crash or a conflict that comes back need no bookkeeping, and a
  later commit on the same lines isn't told again.
- **Everyone involved, the same message:** each side may be the one to
  act, and the branch they land in is where the conflict will surface; one
  text for all keeps them from reading different stories. It informs and
  hints; whether it matters (a throwaway workspace) is the agents' or their
  lead's. gitfold decides nothing, as for following's pauses.
- **Branches without a parent as siblings under the root:** `branch X
  --from origin/main` is the plain way to start a task, and such branches
  land in the main branch, as its children do; taken as built on nothing,
  they would never be checked against each other. The root is the one the
  tree and the views already use.
- **A following child is named for both committed sides:** following's
  pause tells the child to rebase; a notice naming the other would
  contradict it.

**Rejected:** a poller of its own (the sync thread sees commits already);
reading `@committed` or `@live` (see above); a record of the conflicts told
(the difference already says what is new); git hooks (`post-commit`), for
the reasons workspaces don't use them for rebases; strategies of whom to
tell (`act`, `all`), dropped for one rule: everyone involved.

**Limits:** commits made while unmounted or outside workspaces (a fetch,
the main checkout) aren't checked; commits already on a remote aren't
announced (pulled into the main branch's workspace, say), and a branch
pulling its own remote branch announces what others pushed there as its
own. A step whose tip before shares no history with the other side's
reports all its conflicts as new. A merge commit's own changes (a merge of a
branch other than the parent) aren't among the step's paths.

### The commit-graph: git's own cache, kept current

**What:** while mounted, the daemon keeps the repository's commit-graph
current (`src/daemon/commit_graph.rs`): at mount and every ten minutes it runs
git's own task, `git maintenance run --task=commit-graph --auto`, at the
lowest CPU and I/O priority, in a process of its own. git decides: it writes
(`git commit-graph write --reachable --split`, only the commits new since)
once enough reachable commits are missing from it
(`maintenance.commit-graph.auto`, 100; 0 turns it off); not with
`core.commitGraph=false` nor, as for git's own automatic maintenance, with
`maintenance.auto=false`; under git's maintenance lock.

**Why:** gitfold's tree of branches asks git commit walks
(`for-each-ref --no-merged`, merge bases), which walk every commit without a
commit-graph: on Chromium `gitfold changes -- PATH` took 9 s, 8.3 s of it
one such query. A fresh `git clone` has none until `git gc` or `git
maintenance` writes it. git's own task rather than gitfold's check: when to
write, the settings and the lock are git's, as for `git maintenance`.

## Rejected ideas (index)

| idea | why not | where |
|---|---|---|
| Kernel overlayfs (for snapshots or workspaces) | needs root or a user namespace | [FUSE](#fuse-reading-straight-from-the-object-database), [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Escaped slashes in names, one-component revs | not what people type; `@origin/main` unreachable | [names](#names-with-slashes-one-directory-per-component) |
| Snapshot file inodes or per-mount counters for workspace files | writes must keep the inode (shared ones are swapped on `ESTALE` instead); counters invalidate git's index on remount | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold), [shared inodes](#shared-workspace-inodes-swapped-on-estale) |
| Passthrough for writes | needs `CAP_SYS_ADMIN` | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Redirects for renamed lower directories | every lookup, listing and rebase would follow them; copy-on-rename up to a limit instead | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Diff in `~/.local/share` | orphaned diffs | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Workspace listing rebuilt per readdir page | quadratic: 6 s vs 0.16 s prewarm | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Rewriting whiteout/opaque sets on every change | quadratic `rm -r`; append-only log instead | [workspaces](#writable-workspaces-copy-on-write-inside-gitfold) |
| Zero entry TTL for namespace names; zero or short attribute TTLs for the root and namespaces | a lookup per path walk; a getattr of the root per absolute path | [caching](#kernel-caching-does-the-heavy-lifting) |
| Go + go-git | slow object database on large repos | [FUSE](#fuse-reading-straight-from-the-object-database) |
| Node per entry, hash inodes | 610 B/entry, no sharing | [store](#shared-content-addressed-store) |
| `HashMap` keyed by object id for file ids | ~35 MB vs ~5 MB | [store](#shared-content-addressed-store) |
| Reusing a slot for two names | directory hardlink | [inodes](#inode-numbers-computed-for-snapshots-path-derived-for-workspaces) |
| Symlinked `.git` | shares HEAD and index with the main checkout | [worktrees](#snapshots-are-real-linked-worktrees) |
| `git` wrapper on `PATH` | fragile, misses git libraries | [worktrees](#snapshots-are-real-linked-worktrees) |
| Index v2 + sort | twice the size and time | [index](#a-synthesized-git-index-whose-stat-data-matches-the-filesystem) |
| Letting git build the index | re-hashes all content | [index](#a-synthesized-git-index-whose-stat-data-matches-the-filesystem) |
| `index.skipHash` | not tried; reader compatibility | [index](#a-synthesized-git-index-whose-stat-data-matches-the-filesystem) |
| Content load in `open()`, per-handle content map | re-decompression; serialized reads | [caching](#kernel-caching-does-the-heavy-lifting) |
| More threads, readdirplus modes | no effect on cold walks | [caching](#kernel-caching-does-the-heavy-lifting) |
| Every load on the pool; a request thread per CPU | a pool wake per small file (scan 30% slower than with a 16 KiB threshold); request-queue contention | [caching](#kernel-caching-does-the-heavy-lifting) |
| Content prewarm by default | page cache = tree size | [prewarm](#prewarm-instead-of-tricks) |
| Answering searches with `git grep` | silently wrong results, not faster | [prewarm](#prewarm-instead-of-tricks) |
| Virtual assume-valid `.git` for snapshots; serving fsmonitor | no warm gain over the untracked cache; fsmonitor misses Claude Code's scan and needs a complete change log | [prewarm](#prewarm-instead-of-tricks) |
| gitoxide caches | ~1.9 GB, no speedup | [memory](#memory-hygiene) |
| Holding `creating` across a fork | every open waited for a copy | [forks](#forks-commands-on-a-workspaces-stored-state) |
| Read tracking on by default | `R` lines are for several agents on one repository | [overlaps](#overlaps-reads-from-claude-codes-hook-writes-from-stored-state) |
| Hand-built merges for views | each left the next difference from git's | [views](#views-rebuilt-behind-the-kernels-back-then-told-what-changed) |
| `git replay` for moves | experimental; keeps empty commits, no patch-id skipping | [tree](#branches-built-on-branches-git-does-the-moves) |
| Sharing uncommitted work between branches | committed work through parents; the rest only read | [tree](#branches-built-on-branches-git-does-the-moves) |
| Conflict notices from the views, or from a record of what was told | `@committed` has no uncommitted work, `@live` conflicts before the commit, views rest; the difference with the tip before says what is new | [notices](#conflict-notices-told-at-the-commit-pairwise-to-everyone-involved) |

## Known limitations

User-visible effects are listed in docs/reference.md ("Workspaces", "Differences from a
checkout" and "Running it"); this is the why and what it would take.

- **Partial clones** fetch a commit's every missing blob at open, as a checkout
  would (sizes need the blobs): laziness ends at the commit. The remotes are
  read once per mount; the free-space floor is fixed, not an estimate of the
  fetch's size (the server doesn't say before sending). Fetch locks are per
  root tree: two commits opened at once download what they share twice.
  `@<sha>` of a commit the clone lacks isn't fetched (`ENOENT`). A `gitfold
  remove` while mounted fetches on the daemon's single control thread, so
  `version` or another `remove` waits meanwhile. If a branch moves between an
  open's preload and its creation lock, that open fetches under the lock. A
  daemon killed mid-fetch can leave git's `.keep` file pinning a pack.
- **Checkout filters are not applied** (`eol=crlf`, LFS, `ident`,
  `working-tree-encoding`, custom filters). Investigated: gitoxide provides the
  whole pipeline; evaluating attributes for all of Chromium takes 94 ms in
  parallel (630 ms single-threaded) and can mostly be skipped with a pre-filter
  on the few patterns that enable a conversion; on Linux only 1 file in Chromium
  and 19 in Spark need converting. The work: compute converted sizes when a
  snapshot is created (they must match in `stat` and the index), give converted
  files their own file ids, and for LFS fetch missing objects on first read.
- **A rebase copies up every untouched file that changes**, under the exclusive
  lock: cheap after commits, but moving the branch far without touching the
  files (`reset --soft` to an old commit) blocks the workspace for a while
  (0.40 s to copy 2,857 files in Spark). Copying before taking the lock, then
  re-checking, would shorten the wait.
- **Upper files identical to the base are only noticed when written**: a file
  edited and then restored by hand is dropped, but one written just before an
  unmount or daemon restart (written paths are remembered in memory only), or
  among more than 100,000 written while git was busy or rebases kept failing,
  stays in upper until it
  is next written. Only disk use is affected.
- **Files in an opaque directory wait for the next rebase**: the cleanup of
  unchanged files doesn't look below one (a directory recreated over a deleted
  one, or one copied up by a rename); a rebase removes the marker where the new base has a directory, and
  over a file of the new base the directory stays opaque. Only disk use is
  affected.
- **Renaming a directory with more than 10,000 files or 100 MiB of lower
  content returns `EXDEV`** in workspaces (`git mv` of such a directory
  fails), as does one whose copy fails; smaller ones are copied into upper
  while the workspace's file operations wait. Hard links and special files
  are `EPERM`.
- **No file handles in workspaces either**: reads and writes go by path, so I/O
  on a file that was unlinked or renamed over while open fails. Writing (or
  reading) through a descriptor to a file without that permission (created
  with mode 0444, as `tar` and git do, or chmod'ed after opening) works: the
  daemon lifts the owner's bit for its own reopen and restores it, under a lock
  every `stat` of an upper file takes too, so nobody sees the lifted mode
  (`Workspace::open_upper`).
- **Workspace writes go through the daemon** (no passthrough): creating many
  small files is 4-6x slower than on a local disk (Spark's 27,599 files:
  3.00 s vs 0.53 s, the shape of a `node_modules` install), large writes under
  2x, and builds in between: a full `cargo build` of gitfold takes 15.99 s vs
  13.64 s (+17%), an incremental one 3.91 s vs 1.85 s. Each created file costs
  ~6 requests (lookup, create, write, tar's `utimes`, attribute reads after the
  write); the daemon's own work per request was already trimmed (no `mkdir` of
  every ancestor, no `stat` before each write). `FUSE_WRITEBACK_CACHE` would
  batch writes and save the attribute reads, at the cost of the kernel owning
  mtimes; passthrough on a second mount point would give native speed. Creates
  take the workspace lock exclusively, so parallel writers serialize there.
- **A workspace's node table costs ~120 bytes per entry the kernel has looked
  up** (~67 MB for a prewarmed Chromium workspace), against a few MB per
  additional snapshot. Most of it is hash table slack (power-of-two capacities)
  and the names.
- **Branch switching inside a workspace** works as in a worktree but leaves the
  directory named after the old branch, with its state under the old id, and
  the base stops following (syncing waits until HEAD is back on the original
  branch).
- **While mounted, the daemon removes workspaces and snapshots** (`gitfold
  remove`): it holds their state in memory. The command asks it over a Unix
  socket at `.git/gitfold/.control` (`src/daemon/control.rs`), which the repository's
  permissions guard (an abstract socket name could be taken by any local user);
  it is reached as `/proc/self/fd/<dir>/.control`, since socket paths are
  limited to 107 bytes, and the daemon answers only its own user. A refusal's
  kind (not found, changes, in use: `remove`'s exit codes 3, 4, 5) travels on
  the answer's last line, where clients that don't know it just show it;
  `remove --check` is a verb of its own, which daemons that don't know it
  refuse. Without an answer (a daemon from before the control socket, one
  starting), `remove` asks for an unmount; a daemon being unmounted (detached
  while busy, or exiting) refuses, and exits only after a removal in progress.
  For an open workspace, the daemon first runs the checks while it is live (its
  own prewarm walkers don't count as users): whether a process of this user
  uses it (from `/proc`), then those of the offline `remove`; refusals almost
  always happen here, before anything else changes. One that isn't open is only
  checked once, while lookups of its name answer `EBUSY` (it can't be opened
  alongside). Then it takes the workspace out of its registry, so no request
  reaches it (waiting up to 5 s for requests in flight), runs all the checks
  again (what changed meanwhile counts), puts it back if any fails, else
  deletes its state and has the kernel drop the entry. While taken out,
  requests into it answer `EBUSY`, which the kernel doesn't cache (an `ENOENT`
  would leave negative entries for files that exist, if the removal is
  refused), and so do lookups of its name; other workspaces open as usual. A
  snapshot only leaves the root meanwhile (its inodes keep working), and holds
  off opening snapshots for the `/proc` scan and stopping its prewarm walker.
  Removed slots aren't reused: inodes the kernel still holds answer `ENOENT`,
  and a reopened branch gets new ones. Its prewarm walk is stopped only once it
  is taken out, and restarted if the removal is then refused. `remove --check`
  runs the same first checks; for a workspace that isn't open, lookups of its
  name answer `EBUSY` meanwhile.
  A daemon holds an exclusive `flock` on the git common
  directory itself (nothing is created for it) for its whole life, also while
  exiting after an unmount, and through bind mounts or other mount namespaces,
  so a repository has at most one daemon (two would share, and corrupt, the
  stored workspace state); `prune` and an offline `remove` take the same lock.
  Where directories can't be flocked (NFS without `local_lock=flock`), the
  lock file `.git/gitfold/.lock` is used instead (tests force it with
  `GITFOLD_TEST_LOCK_FILE`). Hosts sharing a repository over NFS with
  different `local_lock` options don't see each other's lock.
  `gitfold unmount` waits for this lock, also when the mount was busy and had
  to be detached (it lists the processes using it, from `/proc`, first),
  except when it or a process it runs under (its shell, `make`, ...) is
  inside the mount: it would wait for itself.
- **`..` in directory listings reports the mount root's inode.** A listing
  doesn't know its parent's inode without storing a parent per directory. Path
  resolution uses the kernel's own parent links, so this only affects tools that
  read the `d_ino` of `..`.
- **Snapshots and workspaces are never unloaded** while mounted (kernel caches
  are reclaimable).
- **Each snapshot adds ~195 MB of page cache on open**, mostly the kernel's
  cached directory listings (at least one 4 KiB page per directory, 46k
  directories in Chromium).
- **Errors reach callers only as errno:** a rev that does not resolve is
  `ENOENT` (the daemon log says why), a missing branch `ENOENT` (not logged), a
  branch checked out elsewhere `EBUSY` (logged). Signals unmount cleanly
  (`src/daemon/mod.rs`), but `kill -9` still leaves a stale mount for
  `fusermount3 -u`.

## Future work

Workspaces were built in phases: phase 1 is the copy-on-write core, phase 2
the [invisible rebases](#workspaces-follow-their-branch-invisible-rebases),
phase 3 the management commands (`branch`, `list`, `remove`, `prune`), a
compact node table and write measurements. Next:

- **Faster writes.** `FUSE_WRITEBACK_CACHE` (fewer requests per file, but the
  kernel then owns mtimes, which the index and rebases rely on), or passthrough
  on a second mount point for build output (passthrough needs
  `CAP_SYS_ADMIN`). Builds measured cost little (a
  full `cargo build` +17%); installs of many small files (`node_modules`) are
  the slow case, where opt-in symlinks to real directories for named ignored
  directories would be the cheap fix. See the write numbers in
  [Limitations](#known-limitations).
- **Parallel creates.** Creating an entry takes the workspace lock
  exclusively; per-directory locking would let parallel writers proceed.
