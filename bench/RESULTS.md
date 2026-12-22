# Benchmark results

Machine: 24 cores, 62 GB RAM, NVMe, Linux 6.12. Pack files and the native
checkout are in page cache in all runs. "cold" = fresh mount (kernel FUSE
caches empty), "warm" = repeated run on the same mount. `bench/bench.sh`.

Commands are what a coding agent runs: Claude Code's `grep` (embedded ugrep,
`-G --ignore-files --hidden -I`), `rg`, `find`, and the `--ignored=matching`
`git status` Claude Code runs with its bash edit diff on (fsmonitor disabled).

## 2026-10-25, read-only prototype (no-open, readdirplus, prebuilt node table)

spark: 27.6k files, 210 MB of blobs. Snapshot creation 43 ms.

| cmd         | native warm | mount cold | mount warm |
|-------------|------------:|-----------:|-----------:|
| find        |       44 ms |     256 ms |      88 ms |
| claude-grep |      129 ms |     474 ms |     227 ms |
| rg          |       47 ms |     245 ms |      53 ms |
| git status  |       67 ms |     333 ms |     142 ms |

linux: 97k files, 1.67 GB of blobs. Snapshot creation 277 ms
(tree walk 21 ms, index 33 ms, node table 35 ms).

| cmd         | native warm | mount cold | mount warm |
|-------------|------------:|-----------:|-----------:|
| find        |       89 ms |     584 ms |     162 ms |
| claude-grep |      447 ms |    1841 ms |     703 ms |
| rg          |      104 ms |    1163 ms |     141 ms |
| git status  |      119 ms |     755 ms |     243 ms |

chromium: 512k files, 4.36 GB of blobs, 64 GB pack. Snapshot creation 555 ms
(tree walk 112 ms, index 162 ms, node table 226 ms).

| cmd         | native warm | mount cold | mount warm |
|-------------|------------:|-----------:|-----------:|
| find        |      471 ms |    2747 ms |     838 ms |
| claude-grep |     4159 ms |    8102 ms |    5263 ms |
| rg          |      366 ms |    3208 ms |     524 ms |
| git status  |      862 ms |    4084 ms |    1601 ms |

## What mattered

- `FUSE_NO_OPEN_SUPPORT` (reply ENOSYS to open): removes open/release round
  trips; warm rg went from 177 ms to 42 ms on spark (native 35 ms).
- Loading blob content lazily on first read, not on open: with KEEP_CACHE the
  kernel serves later opens from page cache, so eager loading decompressed
  every blob on every open.
- Long TTLs + FOPEN_KEEP_CACHE + FOPEN_CACHE_DIR: warm runs make almost no
  calls into the daemon (reads == number of files, once per mount).
- Synthesized index with matching stat data: `git status` is clean without
  reading any content (read=6 for 27k files).

## What did not matter (cold find on spark stays ~220-256 ms)

- Worker thread count (1..24), readdirplus vs plain readdir vs auto,
  FUSE_NO_OPENDIR_SUPPORT, prebuilding the node table instead of decoding
  trees on demand. Remaining cold cost looks like per-entry kernel work
  (inode/dentry instantiation) at ~8 us/entry.

## Open items at that point (resolved below)

- ~~Cold content reads bound by decompression~~: wrong, see findings below.
- Cold `git status` issues one lookup per index entry before any readdir, so
  readdirplus cannot pre-populate dentries for it. Solved by the prewarm.

## 2026-10-25, + prewarm + FUSE_NO_OPENDIR_SUPPORT (current defaults)

"cold" here = fresh mount after the default metadata prewarm finished
(`GF_WAIT_PREWARM=1 bench/bench.sh ...`). The prewarm is a parallel walk of
the new snapshot through the mount, started by the daemon right after the
snapshot is created (half the CPUs).

| repo     | snapshot | meta prewarm | content prewarm (opt-in) |
|----------|---------:|-------------:|-------------------------:|
| spark    |    32 ms |        36 ms |    244 ms (210 MB, 8 thr) |
| linux    |    92 ms |        67 ms |  1007 ms (1.67 GB, 8 thr) |
| chromium |   567 ms |       387 ms |  2630 ms (4.36 GB, 24 thr) |

chromium (512k files):

| cmd         | native warm | mount cold | mount warm |
|-------------|------------:|-----------:|-----------:|
| find        |      473 ms |     351 ms |     351 ms |
| claude-grep |     4231 ms |    5059 ms |    4609 ms |
| rg          |      371 ms |    2868 ms |     407 ms |
| git status  |      884 ms |    1156 ms |    1153 ms |

linux (97k files):

| cmd         | native warm | mount cold | mount warm |
|-------------|------------:|-----------:|-----------:|
| find        |       71 ms |      53 ms |      52 ms |
| claude-grep |      378 ms |     898 ms |     432 ms |
| rg          |       89 ms |     854 ms |      90 ms |
| git status  |       92 ms |     135 ms |     137 ms |

With `--prewarm content`, the first rg on chromium is 495 ms instead of 2868 ms.

### Findings

- Decompression is not the bottleneck: `gitfold bench-read` decompresses all
  of chromium's 4.36 GB in 760 ms on 24 threads (5.7 GB/s; 571 MB/s on one
  thread). The earlier "contention" reading was wrong: blob_ms is summed
  across threads, not wall time.
- Remaining cold content cost is per-file FUSE read round trips + page cache
  fill (~570k reads on chromium), not inflate.
- FUSE_NO_OPENDIR_SUPPORT removes an opendir/releasedir per directory per walk;
  listings stay cached. Warm find/git status went from ~2x native to <=1.3x.
  Side effect: the kernel caches the root listing too, so root mtime is bumped
  on snapshot creation and root attrs have zero TTL.
- Content prewarm costs page cache equal to the tree size; keep opt-in.

## 2026-10-25, shared store: memory with several snapshots

Model: every git tree decoded once into a 16 B/entry table shared by all
snapshots; one file id per distinct (blob, mode); file inode = file id, so the
kernel shares inodes and page cache across snapshots; per snapshot only one
8 B record per directory. Constant mtime (2020-01-01) for all entries.
Plus allocator fixes: fixed M_MMAP_THRESHOLD, malloc_trim after snapshot
creation and once reads go idle. `/tmp/gf-mem2.sh`-style run, chromium:

| step                         | daemon heap | kernel slab | page cache |
|------------------------------|------------:|------------:|-----------:|
| open @HEAD                   |       83 MB |     +561 MB |    +194 MB |
| open @HEAD~100               |       85 MB |     +713 MB |    +388 MB |
| open @HEAD~1000              |       90 MB |     +869 MB |    +582 MB |
| open @HEAD~5000              |      102 MB |    +1036 MB |    +775 MB |
| rg in @HEAD (2900 ms)        | 107 MB idle |    +1109 MB |   +5633 MB |
| rg in @HEAD~100 (400 ms)     | 108 MB idle |    +1109 MB |   +5677 MB |
| rg in @HEAD~1000 (530 ms)    | 107 MB idle |    +1112 MB |   +6078 MB |
| rg in @HEAD~5000 (660 ms)    | 107 MB idle |    +1119 MB |   +6838 MB |

Before (per snapshot, no sharing): ~390 MB heap (342 MB in the cleaner
measurement below) (1 GB after reads),
~600 MB slab, +4.2 GB page cache once grepped. For these 4 snapshots that
would be ~4 GB heap, ~2.4 GB slab, ~17 GB page cache.

Per additional snapshot now: heap +2..12 MB, slab ~+160 MB (dentries and
directory inodes stay per snapshot), page cache ~+190 MB on open (per-snapshot
directory listing pages + its git index file) plus only content not seen in
other snapshots when read. Snapshot creation for nearby commits ~230 ms
(new trees 2-40 ms; rest is index synthesis: sort, write, SHA-1 of ~60 MB).

Speed unchanged vs previous defaults (chromium warm: find 349 ms, rg 416 ms,
git status 1140-1160 ms; linux warm rg 92 ms).

Known gap: content is served in repository form. Checkout conversions from
.gitattributes (eol=crlf, LFS smudge, ident, filters) are not applied, so
e.g. spark's *.cmd files have LF instead of CRLF; git status is still clean.

## 2026-10-25, index v4 streaming + compact file-id table

- Tables keep git tree order (dirs compare as `name/`), so a depth-first walk
  emits index order: entries are streamed into an index v4 file (path prefix
  compression) with no per-entry allocation and no sort. Chromium index
  70 MB -> 38 MB; index phase ~160-230 ms -> 67-87 ms.
- File-id table: hashbrown HashTable<u32> hashed/compared through the file
  records instead of HashMap<(ObjectId, EntryKind), u32>: ~35 MB -> ~5 MB.

Chromium, 4 snapshots (HEAD, ~100, ~1000, ~5000):

| step            | heap before | heap now | snapshot creation now |
|-----------------|------------:|---------:|----------------------:|
| open @HEAD      |       83 MB |    59 MB |                556 ms |
| open @HEAD~100  |       85 MB |    61 MB |   122 ms (was 225 ms) |
| open @HEAD~1000 |       90 MB |    66 MB |   124 ms (was 242 ms) |
| open @HEAD~5000 |      102 MB |    77 MB |   171 ms (was 274 ms) |
| idle after rg   |      107 MB |    82 MB |                       |

git status unchanged with v4 (1140-1160 ms warm). Per-snapshot page cache on
open (~195 MB) is dominated by the kernel's cached directory listings (>= one
4 KB page per directory, 46k dirs), not the index.

## Checkout filters (eol / LFS): measured cost of attribute evaluation

`gitfold bench-attrs` (chromium, 512k files): building a gix index from the
tree 190 ms; attribute lookups 580-630 ms single-threaded, 89-94 ms parallel.
Files that would need conversion with Linux defaults: chromium 1
(`text eol=crlf`), spark 19 (*.cmd/*.bat), linux 0 (no .gitattributes).

## Additional measurements (logged retroactively, 2026-10-25)

Taken during development on the same machine; referenced by README.md and
ARCHITECTURE.md. Sizes are decimal (MB = 10^6 bytes) unless marked MiB.

Repository sizes: spark 27,599 files, 210 MB of blobs at HEAD; Linux kernel
97,203 files, 1.67 GB; chromium 511,958 files, 4.36 GB (4,158 MiB), 64 GB pack.

Object database access (spark, warm): `git cat-file -p` per file, 200 random
files: 472 ms (~2.4 ms per process); one `git cat-file --batch` for the same
200 files: 37 ms; `git grep -c SparkContext HEAD`: 250 ms; Claude Code's
grep (embedded ugrep) on the native checkout: 102-104 ms; rg: 30-35 ms.

open vs no-open (spark, `bench/probe.sh`, directories warm, content cold/warm):
with kernel opens rg 276 ms cold / 177 ms warm; with FUSE_NO_OPEN_SUPPORT
186 ms / 42 ms; native warm 35 ms. This run is separate from the bench.sh
table above (native rg 47 ms there).

Snapshot overlap, chromium (by object id, from `git ls-tree -r -t`):

| vs HEAD   | committed before HEAD | trees shared | files shared | entries in unshared trees |
|-----------|----------------------:|-------------:|-------------:|--------------------------:|
| HEAD~100  |              ~22 h    |        99.4% |       99.94% |                      2.3% |
| HEAD~1000 |              ~2.3 d   |        95.3% |        99.2% |                     16.2% |
| HEAD~5000 |              ~6.5 d   |        81.2% |        96.1% |                     37.0% |

Old per-node design: 342 MB heap after creating one chromium snapshot of 558k
entries, ~610 bytes per entry.

Daemon heap after one full content read of chromium (rg over everything),
old per-node design, by setting:

| setting                                              | heap    |
|------------------------------------------------------|--------:|
| defaults then (32 MB/thread object cache set by gitfold, 96 MB/thread delta-base cache, 512 MB blob cache) | 4451 MB |
| delta-base cache 0                                   | 3117 MB |
| object cache 0                                       | 3335 MB |
| object cache 0 + delta-base cache 0                  | 2509 MB |
| ... + blob cache 64 MB                               | 1015 MB |
| MALLOC_ARENA_MAX=2 alone                             | 4073 MB |

Speed with object and delta-base caches off: unchanged (cold rg 2600 ms vs 2900 ms,
warm unchanged); bench-read 24 threads 6.6 GB/s vs 5.5 GB/s.

glibc retention, shared store, 4 chromium snapshots: heap 904 MB after the
first full rg; with a fixed M_MMAP_THRESHOLD 296-385 MB; with the idle trimmer
107 MB once reads stop.

Prewarm content, chromium: 3800 ms with 8 threads, 2600 ms with 24.

After index buffer preallocation (latest build): nearby chromium snapshots
97 ms (HEAD~100) and 116 ms (HEAD~1000); first snapshot 556-814 ms across runs
(tree decoding varies run to run).

bench-attrs, chromium: attribute lookups 630 ms single-threaded and 94 ms
parallel in the corrected measurement.

Not measured: time of `git worktree add` on a 20-40 GB monorepo.

## 2026-10-25, writable workspaces (phase 1) and read-write mount

Spark (scratch clone; workspace on a branch at HEAD vs snapshot @HEAD, same
mount, after prewarm; first / second run):

| cmd        | snapshot      | workspace     |
|------------|---------------|---------------|
| find       | 12 / 12 ms    | 11 / 11 ms    |
| rg         | 185 / 61 ms   | 196 / 45 ms   |
| git status | 118 / 71 ms   | 131 / 75 ms   |

Fixes found while measuring:

- Workspace readdir rebuilt the merged listing for every page the kernel asked
  for (quadratic in a 7.5k-entry directory) and stat-ed every entry: prewarm of
  a spark workspace 6000 ms. Listing built once per directory and cached while
  paged, lower entries taken from the tree table without a stat: 111-162 ms.
- Root and namespace directories (`feature/` for `feature/x`) had a zero TTL for
  both entry and attributes, so every path walk through `feature` was a lookup:
  3 rg runs in `feature/x` made 30,469 lookups. Entries now get a long TTL
  (`entry_with_ttls`): 52 lookups. Namespace attributes get a 1 s TTL instead
  of 0, because `default_permissions` re-checks them on every path walk:
  getattr 64,426 -> 34,009 (snapshot: 33,981).
- The mount is now read-write (workspaces), and on a writable mount the kernel
  marks atime stale after each readdir/read, so the next stat goes to the daemon.
  Chromium first find after prewarm went 351 -> 759 ms, first git status
  1160 -> 1290 ms; prewarm now stats each directory (and file, for content
  prewarm) after reading it: back to 352 ms and 1177 ms. `default_permissions`
  itself made no difference (63 ms vs 63 ms spark cold find without the fix).

Chromium snapshot after these changes: find 352 / 351 ms, rg 2970 / 433 ms,
git status 1177 / 1167 ms, Claude's grep 5443 / 4646 ms (native 471, 370, 908,
4243 ms).

Chromium workspace on a new branch at HEAD: open 845 ms (worktree registration
+ index), prewarm 1434 ms; find (bfs) 90 / 86 ms for all 511,663 regular files; git
status (Claude's invocation) 1227 / 1226 ms; rg 3413 / 416 ms; an edit shows
as ` M README.md`.

`tests/workspace.sh ~/work/spark`: 39 checks (edits, truncation, chmod,
symlinks, utimes, deletions, opaque recreated directories, renames incl. EXDEV
fallback, git add/commit, persistence across remount, namespaces, slashed rev
snapshots, refusing a branch checked out elsewhere, read-only snapshots/root),
all passing.

## 2026-10-26, workspace review fixes and re-measurement

Fixes from code review (all covered by `tests/workspace.sh`, now 53 checks):
listing invalidation after (not before) each mutation, lock before path
resolution, setattr without following symlinks (utimensat AT_SYMLINK_NOFOLLOW),
atomic rmdir emptiness check, copy-ups via a private tmp/ directory, upper
directories created 0755 regardless of umask, fsync passed through, node table
freed on kernel forget (re-created files get their path-derived inode back),
bare repositories' HEAD not treated as a checkout, workspace index written from
the branch tip when a registration is (re)created.

Markers as an append-only log (compacted on open and in process): `rm -r` of
spark's 7.5k-file `sql/hive/src/test/resources/golden` in a workspace takes
199-226 ms; the log stays bounded (~130 kB right after, 72 bytes after the next
open). The previous whole-file rewrite per change was quadratic.

Chromium, one session, current build (first / repeat; native column from the
same session; `find` is GNU find, run by bench.sh):

| cmd        | native        | snapshot      | workspace (fresh) |
|------------|---------------|---------------|-------------------|
| open       |               | 839 ms        | 847 ms            |
| prewarm    |               | 641 ms        | 1366 ms           |
| find       | 474 / 473 ms  | 355 / 353 ms  | 353 / 350 ms      |
| git status | 864 / 881 ms  | 1145 / 1131 ms| 1200 / 1171 ms    |
| rg         | 367 / 366 ms  | 2975 / 403 ms | 3357 / 410 ms     |
| Claude grep| 4226 / 4256 ms| 5287 / 4599 ms|                   |

Snapshot prewarm 641 ms vs 387 ms before the read-write mount (it now stats each
directory it read). The earlier "workspace find 90 ms" was measured with
Claude Code's `find` shell function (bfs), not GNU find, and is not comparable.

Daemon heap with one chromium workspace: 177 MB after prewarm, 58 MB with
`--prewarm none` (node table ~120 MB, ~215 B per looked-up entry). One snapshot
alone: 59 MB.

## 2026-10-26, second review round

Fixed (and covered by `tests/workspace.sh`, 57 checks): nodes are claimed
together with the kernel reference in one locked step (a separate count raced
with `forget` and could free a node the kernel still used); listings no longer
create nodes (readdirplus claims per sent entry and gives back entries that
don't fit); freed directory nodes drop their child maps; `tmp/` is cleared on
open and a failed copy-up removes its temp file (leftovers made later copy-ups
fail with EEXIST); whiteouts are logged before the upper file is removed, and
before a rename (crash ordering); `base` is written atomically, worktree
registrations write HEAD last and are rewritten if incomplete; copy-up, create
and mkdir set exact modes regardless of the daemon's umask; reads, readlink,
getattr and lookup resolve and read under the workspace lock; a cached listing
is dropped only when a request starts past its end (it was rebuilt by the
kernel's closing request); markers are ordered sets, so "markers below a
directory" is a range query instead of a full scan.

No speed or memory change: spark warm find 29 ms, rg 45 ms, git status 70 ms;
chromium workspace after prewarm 176 MB heap, GNU find 350 / 352 ms, git status
1190 / 1187 ms, prewarm 1344 ms.

## 2026-10-26, third review round

Fixed (and covered by `tests/workspace.sh`, now 61 checks): readdirplus pages
are served with the workspace lock held (`Workspace::page`), so a racing `rm`
can't make a page hand the kernel a node for the deleted name (stress test:
300 create/delete cycles while `ls -l` loops, no phantom entries); the
workspace base is pinned by `refs/gitfold/<id>` so `git gc` can't prune it
after amend/rebase/reset; listings no longer cache stat data for upper
entries, so writes and attribute changes don't invalidate cached listings
(only structural changes and copy-ups do); plain-readdir inode numbers probe
like real allocation; `mknod`/`link` outside workspaces answer EROFS;
removing the virtual `.git` answers EPERM; atomic writes are synced before
the rename. Spark speed unchanged (warm find 30 ms, rg 45 ms, git status 74 ms).

## 2026-10-26, fourth review round

No critical or major findings. Minor fixes (tests/workspace.sh now 62 checks): snapshot files and
directories report no write bits (`test -w` used to say yes on a mount that is
no longer `ro`); listings are invalidated as soon as a copy-up or creation
happens, even if the rest of the operation then fails.

## 2026-10-26, phase 2: invisible rebases

Workspaces now move their base to the branch tip (1 s poll, only while git is
idle). Spark workspace, times from the daemon log (whole rebase / with the
workspace lock held):

| change                                   | copied up | dropped | total     | locked    |
|------------------------------------------|----------:|--------:|----------:|----------:|
| commit of 200 edited files               |         0 |     200 |  14.21 ms |  11.58 ms |
| commit of 2,000 edited files             |         0 |   2,000 |  80.08 ms |  61.90 ms |
| `reset --soft HEAD~303` (2,858 changed)  |     2,857 |       0 | 408.17 ms | 404.34 ms |
| `reset --soft` back to the tip           |         0 |   2,857 | 109.18 ms | 109.18 ms |

Of the 2,858 paths the reset changed, 2,857 were files the view showed (copied
up) and 1 a file only the older commit had (whited out).

The first version synced the whole file system (`syncfs`) on every rebase: 549 ms
for the 200-file commit. It now syncs only what the rebase created (files,
directories, the marker log): `fsync` per file up to 64 of them, one `syncfs`
above that (with an fsync per file, the 2,857-copy rebase took 2,260 ms instead
of 404 ms). `git status` after each commit and after the reset back to the tip:
0 lines, 73 ms (clean by stat alone: dropped files keep their mtime and ctime);
after `reset --soft HEAD~303` it lists the undone commits' files as staged.
`tests/rebase.sh`: 101 checks (merges and rebases with conflicts, `--abort`,
stash, amend, resets, recreated directories, file/directory type changes, a
rebase retried after failed copies, a stale opaque marker, bisect, an external
`update-ref`, 20 chained `commit && status && cat` runs racing the rebases),
all passing.

## 2026-10-26, phase 3: compact node table, writes

Node table: one hash table of 32-byte records keyed by local id, names in one
shared buffer (compacted when mostly garbage), and a (parent, name) index of
local ids only, replacing a map of boxed nodes plus a per-directory map of
boxed names. Chromium workspace, daemon anonymous memory after prewarm
(558,320 entries), two runs each:

| build                    | anonymous memory (MB) | node table (MB, minus 58 MB baseline) |
|--------------------------|----------------------:|--------------------------------------:|
| before                   | 182.2 / 181.8         | ~124 (~222 B/entry)                   |
| names inline, flat index | 148.9 / 148.5         | ~91 (~163 B/entry)                    |
| final                    | 125.0 / 125.1         | ~67 (~120 B/entry)                    |

56% of Chromium's names are longer than 23 bytes, so inline names alone saved
little. Speed unchanged (before / after, ms, two runs): GNU find 345 347 /
346 344, git status 1203 1172 / 1202 1188, rg 4132 1413 / 4040 1412 (this `rg` is `rg -q` of a never-matching pattern
on the mount path, not `bench.sh`'s invocation, hence the slower repeat).

Writes (`bench/writes.sh ~/work/spark`, ms, two runs each; native is a plain
directory on the same ext4 disk):

| workload                            | native  | workspace (before) | workspace |
|-------------------------------------|--------:|-------------------:|----------:|
| untar the checkout (27,599 files, 227 MiB) | 525 530 | 3448 3354          | 2997 2801 |
| rm -r of it                         | 326 329 | 1301 1218          | 1234 1231 |
| write a 1 GiB file                  | 397 391 | 766 722            | 772 711   |
| cp -r sql/ (21,094 files)           | 479 462 | 2240 2171          | 1810 1832 |
| append to 1000 files                | 31 30   | 111 44             | 114 43    |

"Before": creating a file `mkdir`ed every ancestor directory in upper (each
failing with EEXIST) and stat-ed the new path three times; a write stat-ed the
file before opening it. Now a create is a stat of the parent, open, fchmod and
fstat, and a write opens first (`O_NOFOLLOW`), copying up only if the upper file is missing (ENOENT/ENOTDIR). In a
separate run with counters (untar of `sql/` and `cp -r sql/`: 46,113 created
files and directories) the daemon counted per created entry 1.0 lookups, 1
create, 1.2 writes, 0.5 setattrs (tar's utimes) and 2.4 getattrs (the kernel
re-reads attributes after a write), ~6 requests; during that untar (2,513 ms)
it was busy 1,780 ms, mostly in system calls. Writes are already up to 1 MB per request (the kernel's
`max_pages` limit).

## 2026-10-26, copy-on-rename

Renaming a workspace directory with lower content used to return EXDEV (`git mv`
of a directory from the base commit failed). It is now copied into upper first,
up to 10,000 files or 100 MiB. Spark, `rename(2)` of `sql/hive/src/test/resources/golden`
(7,500 files, 19 MB) in a fresh workspace, `--prewarm none`: 234 ms; `git
status --porcelain` right after: 663 ms (7,507 lines: the old files deleted,
the new directory untracked; nothing staged). `sql/` (21,094 files)
still returns EXDEV.

## 2026-10-26, builds in a workspace

`cargo build --offline` (debug) of gitfold itself: a workspace vs a native clone
on the same ext4 disk, dependencies in the shared cargo cache. The workspace's
`target/` (715 MB, 1,677 files; 1,938 counted as ignored by `gitfold list`)
lives in upper.

| build                                  | native   | workspace |
|----------------------------------------|---------:|----------:|
| full                                   | 13642 ms |  15990 ms |
| incremental (one source file touched)  |  1851 ms |   3905 ms |
| no-op                                  |   165 ms |    357 ms |
| `git status --porcelain` after         |     4 ms |      4 ms |

Large build outputs cost little (full build +17%); the incremental rebuild is
2.1x, mostly relinking the debug binary through the daemon. Many small files
are the expensive case: untarring Spark's 27,599 files takes 2997 ms vs 525 ms
(see "phase 3"), which is what a `node_modules` install looks like (`npm` was
not available to measure directly).

## 2026-10-26, `git worktree add` on Chromium

The comparison the README leads with, on the Chromium bench clone (pack in page
cache): `git worktree add --detach <dir> HEAD` took 17299 ms, and 17218 ms on a
repeat after removing it; the worktree uses 5,634 MiB of disk. A gitfold
workspace of the same commit opens in 845 ms and copies nothing.

## 2026-10-26, negative entries and long TTLs for the root

Reported from a large corporate repository: warm `rg` ~10x slower than native,
most of its `stat` calls failing (per-directory probes of `.gitignore`,
`.ignore`, `.git`). Lookups of missing names answered ENOENT, which the kernel
doesn't cache, and the root's zero attribute TTL made every absolute path
through the mount refresh the root's attributes (`default_permissions`
re-checks every directory on the way).

Spark snapshot, one process stat-ing `.ignore`, `.gitignore` and `.git` in each
of its 3,558 directories by absolute path, or by relative path from the
snapshot root, three runs per fresh mount (`--prewarm none`):

| build           | absolute paths (ms) | relative paths (ms) | lookups (3 runs) |
|-----------------|--------------------:|--------------------:|-----------------:|
| before          | 222 191 187         | 145 111 112         | 35,568           |
| after           | 155 16 17           | 150 13 12           | 14,234           |
| native checkout | 12 11 12            | 9 9 9               |                  |

After, only the first run asks the daemon (3,557 directories plus 10,674
missing names). An intermediate build with negative entries but the old root
TTL took 109 ms by absolute path vs 12 ms by relative path: one `getattr` of
the root per absolute path.

The root and namespace directories now get 1-year TTLs like everything else;
the daemon invalidates their attributes and listings (fuser's notifier) when a
lookup adds a name. Negative entries are cached forever in snapshots and
workspaces, and for dot names in the root and namespaces too. `rg --files` of
the snapshot (ripgrep 15.2, default options) was already near native (24-27 ms
vs 20-26 ms) both before and after: this ripgrep doesn't probe every directory.

## 2026-10-26, cache tree in the synthesized index

Reported from a large corporate repository: git's untracked cache (`UNTR`,
which git adds to an existing index itself) was there but the cache tree
(`TREE`) wasn't, and adding it halved `git status` there. Git writes the
cache tree on commit (and `read-tree`), not when `status` refreshes the index,
so a registration's index went without it until the first commit.

Chromium bench clone, snapshot of HEAD on a fresh registration, after
prewarm, `git status --porcelain`, four runs per round:

| build           | runs, round 1 / round 2 (ms)          |
|-----------------|---------------------------------------|
| without `TREE`  | 1305 946 946 949 / 1128 949 954 939   |
| with `TREE`     | 907 728 718 722 / 902 718 730 725     |
| native checkout | 887 882 866 (three runs)              |

The index grows from 39,918 KiB to 41,535 KiB (46,362 cache tree nodes, all
equal to those `git read-tree HEAD` writes); opening the snapshot took the same
time (867 / 876 ms without, 860 / 840 ms with).

## 2026-11-12, prewarm threads per walk: 4 instead of half the CPUs

Reported from a monorepo of over a million files: a request cost under 20 µs
with up to 4 in flight and several times that with 8-16, so two walks of half the CPUs each (the old
default) kept the daemon saturated. The default is now 4 threads per walk.

Chromium bench clone, 24 CPUs, otherwise idle, metadata walk right after
opening (one run each, ms):

| walk      | 12 threads (old default) | 4 threads |
|-----------|-------------------------:|----------:|
| snapshot  | 481 479                  | 699 713   |
| workspace | 1343                     | 1098      |

Alone on an idle machine a snapshot walk takes longer with 4 threads; a
workspace walk, whose requests cost more in the daemon, already got faster.
With several walks (or agents) at once, fewer threads per walk leave the
daemon room.

## 2026-11-12, re-measurement of the README table

After the cache tree, the prewarm queue (4 threads per walk) and the other
changes since the last full run. Chromium bench clone (511,958 files), 24
CPUs, `GF_WAIT_PREWARM=1 bench/bench.sh ~/work/bench/chromium
PermissionRequestManager`, and the same with `GF_TARGET=<branch>` for a fresh
workspace (a branch at HEAD; `bench.sh` gained `GF_TARGET` and prints the
daemon's anonymous memory). ms, first run / repeat on a fresh mount after
prewarm; native from the same runs:

| cmd         | native          | snapshot     | workspace    |
|-------------|-----------------|--------------|--------------|
| open        |                 | 856          | 868          |
| prewarm     |                 | 698          | 1159         |
| find        | 467 / 478       | 349 / 352    | 351 / 351    |
| Claude grep | 5236 / 4223     | 5950 / 4188  | 5695 / 4119  |
| rg          | 376 / 365       | 2871 / 405   | 3266 / 395   |
| git status  | 865 / 861       | 884 / 706    | 942 / 721    |

Native from the workspace run: find 475 / 466, Claude grep 4172 / 4227, rg
360 / 362, git status 869 / 849. Daemon anonymous memory after the warm runs:
snapshot 63 MB after find, 64 MB after git status, 73 MB after Claude grep,
216 MB right after rg (the content cache, trimmed once reads stop);
workspace 124, 123, 134 and 298 MB.

`git status` (Claude Code's bash-edit-diff invocation, `--ignored=matching`, so without
git's untracked cache) is now as fast as native on the first run and faster
on the repeat: 1145 / 1131 ms for a snapshot and 1200 / 1171 ms for a
workspace before the cache tree.

## 2026-11-12, partial clones: finding missing objects

A partial clone's tree load tries every child to list everything missing at
once. gitoxide rescans the pack directory (under a store-wide lock) on every
lookup that misses, so with handles left at the default refresh mode each
absent blob cost a rescan. 60,000 files, `blob:none` clone, unreachable
remote, time until the open fails (the walk, then a fast-failing fetch):

| packs | refresh on every miss | refresh once, then none |
|------:|----------------------:|------------------------:|
| 1     | 2,250 ms (review)     | 1,288 ms                |
| 41    | 19,342 / 19,204 ms    | 1,284 / 1,268 ms        |

Every fetch adds a pack, so the old cost grew with use.

## 2026-11-12, Claude Code's per-command scan with git's untracked cache

After every Bash command Claude Code runs `git --no-optional-locks status
--porcelain --untracked-files=normal --ignore-submodules=dirty` (fsmonitor
and hooks off); it has no `--ignored`, so the untracked cache can serve it.
On a spark workspace (27.6k files, 3,558 directories), warm, 10 runs each:

| core.untrackedCache                   | per scan | directories listed (`opendir`) |
|---------------------------------------|---------:|-------------------------------:|
| false                                 |    41 ms |                          3,558 |
| true (filled by a plain `git status`) |    19 ms |                              0 |

The scan never writes the cache (`--no-optional-locks`). With
`--ignored=matching` git bypasses the cache and lists every directory.
Results matched uncached runs after additions and removals in lower and
upper directories, `.gitignore` edits, commits, `stash -u`, `clean` and an
invisible rebase.

## 2026-11-14, opens: what seeing every read would cost

`bench/opens.sh`: a fresh workspace (prewarm none) per repo, mode and command;
cold = first run, warm = median of three; opens per run from the daemon's
counters. "open" is `--kernel-open` (every `open()` a round trip, contents
still cached: `FOPEN_KEEP_CACHE`), "no-open" the default.

| repo (files)    | cmd         | no-open cold | open cold | no-open warm | open warm | opens/run |
|-----------------|-------------|-------------:|----------:|-------------:|----------:|----------:|
| spark (28k)     | rg          |       201 ms |    278 ms |        37 ms |    146 ms |    26,892 |
| spark           | claude-grep |       419 ms |    457 ms |        97 ms |    151 ms |    27,605 |
| spark           | tar         |      1585 ms |   1834 ms |       311 ms |    545 ms |    24,106 |
| linux (97k)     | rg          |       906 ms |   1062 ms |        84 ms |    510 ms |    97,508 |
| linux           | claude-grep |      1351 ms |   1487 ms |       357 ms |    689 ms |    97,506 |
| linux           | tar         |      9753 ms |   6820 ms |       966 ms |   1684 ms |    97,055 |
| chromium (512k) | rg          |      3757 ms |   5063 ms |       400 ms |   2680 ms |   509,973 |
| chromium        | claude-grep |      9037 ms |   9866 ms |      4168 ms |   4326 ms |   511,600 |
| chromium        | tar         |     29409 ms |  34593 ms |      4827 ms |   9743 ms |   510,674 |

`find` and Claude Code's `git status` open no files (git: 6-224 opens) and are
unchanged. An open costs about 4.5 µs; it is seconds per search only on large
trees, but agents search often. So read tracking doesn't use opens
(ARCHITECTURE, "Overlaps"). `claude-grep` hides most of it (ugrep is slow on its own); Claude
Code's Grep tool runs `rg`.

## 2026-11-17, re-measurement after the tree of branches

After branches built on branches, following (a daemon thread walking the tree every second), views
(`@committed`, `@live`, a request gate, new names under `@`) and the follow-ups. Same machine and
command as 2026-11-12: `GF_WAIT_PREWARM=1 bench/bench.sh ~/work/bench/chromium
PermissionRequestManager`, and `GF_TARGET=<branch>` for a fresh workspace. ms, first run / repeat
on a fresh mount after prewarm (2026-11-12 in brackets):

| cmd         | native      | snapshot                    | workspace                   |
|-------------|-------------|-----------------------------|-----------------------------|
| open        |             | 882 (856)                   | 906 (868)                   |
| prewarm     |             | 703 (698)                   | 1153 (1159)                 |
| find        | 474 / 474   | 350 / 348 (349 / 352)       | 351 / 353 (351 / 351)       |
| Claude grep | 5214 / 4228 | 7142 / 4187 (5950 / 4188)   | 5685 / 4167 (5695 / 4119)   |
| rg          | 375 / 362   | 2624 / 407 (2871 / 405)     | 2960 / 412 (3266 / 395)     |
| git status  | 855 / 855   | 881 / 697 (884 / 706)       | 944 / 714 (942 / 721)       |

No regression: everything is within run-to-run noise. The one outlier, the snapshot's first Claude
grep (7142 ms), is a first cold read of 4 GB of blobs; the workspace's first run, on the same data,
matches 2026-11-12 (5685 vs 5695), as do all repeats. Daemon anonymous memory after the warm runs:
snapshot 63, 77, 256 and 64 MB (2026-11-12: 63, 73, 216, 64; the rg figure is the transient
content cache), workspace 124, 135, 292 and 124 MB (124, 134, 298, 123).

`git status` in the workspace now prints one line natively absent: `!! .task`, the task folder's
symlink, listed only because Claude Code's invocation asks for ignored files (`--ignored=matching`).
It came with task folders (2026-11-13), not with this work.

Idle cost of the new daemon threads: a mounted Chromium clone with a workspace open, nothing
changing, used 2 clock ticks (20 ms) of CPU in 60 s.

## 2026-11-17, the tree of branches and views

`bench/tree.sh ~/work/bench/chromium PermissionRequestManager`, same machine as above, release
build. It mounts the clone (default flags) and builds a family at HEAD: `n` with one commit, and
`a`, `b`, `c` built on it (`--parent n`), each three commits on files of its own, `a` and `b` both
also appending to `AUTHORS` (one conflict, listed in `.gitfold-conflicts`). Commits are made
without a checkout (a temporary index, `commit-tree`). `a`, `b` and `c` have workspaces, each with
one uncommitted edit. Other families for the move and landing rows, below; everything is deleted
at the end. "reads" cats 1,023 files (every 500th of `git ls-files`, 8 MB). ms; cold = fresh
mount, warm = repeat; two full runs, which agreed within a few %, the second shown.

Bulk reads. first: the first access on a fresh mount (`@HEAD`: `stat`, then its metadata
prewarm is waited for, as bench.sh does; a view: `cat .gitfold-conflicts`, i.e. made and merged);
complete: until `@live` shows all three members' uncommitted edits (polled). Views have no
prewarm.

| cmd         | `@HEAD` (prewarmed) | `@committed/n`  | `@live/n`                     |
|-------------|---------------------|-----------------|-------------------------------|
| first       | 863-895             | 771-803         | 5766-5795, complete 15.7-16.0 s |
| find        | 350 / 350           | 2904 / 720      | 2755 / 764                    |
| Claude grep | 5193 / 4144         | 8718 / 4655     | 8811 / 5320                   |
| rg          | 2598 / 406          | 3687 / 428      | 3586 / 1402                   |
| reads       | 56 / 26             | 100 / 31        | 86 / 28                       |
| daemon RSS  | 85 MB               | 86 MB           | 260 MB                        |

(`@live` cold/warm are measured once the view is complete.)

Views, refresh and rest:

| what | first | repeat |
|---|---:|---:|
| `@live`: an edit saved in `a`'s workspace, until seen in the view (3 rounds) | 4042 | 4043, 3924 |
| `@committed`: `git commit` in `c`'s workspace, from its end until seen | 596 | 755 |
| resting view (`GITFOLD_VIEW_REST_SECS=5`, rested 10 s), nothing changed: `@committed` | 3 | 3 |
| same, `@live` | 189 | 3 |
| `@live`, an edit saved in `a` while it rested, the first access (sees it) | 1081 | 988 |
| `@committed`, a commit on `b` while it rested, the first access (sees it) | 17 | 17 |

Branch operations (total wall time of the command):

| what | first | repeat |
|---|---:|---:|
| `gitfold branch t --from a --from c` (no conflict; opens `t`, git merges there) | 3816 | 3748 |
| `gitfold branch t -w --from a --from c` (each with an uncommitted edit, both carried) | 7978 | 7184 |
| native: `git switch -c t a && git merge c` in a full worktree | 2063 | 1607 |
| native: `git merge-tree --write-tree a c` (in memory) | 3 | 3 |
| `gitfold parent u1 --update`, u1 without a workspace (2 commits onto a new parent commit) | 112 | 107 |
| native: `git replay --onto` of the same (in memory, no refs) | 79 | 77 |
| `gitfold parent u2 --update`, u2's workspace open, clean | 1946 | 1944 |
| same, with an uncommitted edit (carried) | 4961 | 4838 |
| native: `git rebase` in a full worktree, clean | 1969 | 1936 |
| native: `git rebase --autostash` there, with an uncommitted edit | 5257 | 5116 |
| `gitfold parent c7` (c7 on p7 on g7), p7 not landed | 72 | 73 |
| same after p7 is squash-merged into g7 and g7 moved on (note computed) | 56 | 57 |
| `gitfold changes -- AUTHORS`, 11 branches, 11 workspaces | 9059 | 9120 |
| `gitfold changes -- docs` | 9149 | 9122 |

The landing rows are the same with the recorded check dropped (`git config --unset
branch.c7.gitfoldLanding`): 72 and 57 ms. Landing is checked against the parent's parent (`g7`)
because the script doesn't touch main; the not-landed row checks `origin/main` and `main` too.

Notes:

- **`gitfold changes -- PATH` takes 9 s, and that is git, not gitfold:** 8.27 s of it is `git
  for-each-ref --no-merged=origin/main refs/heads` (GIT_TRACE2_PERF), which, for a branch that is
  not merged, walks all of `origin/main`'s 1.85M commits: this clone has no commit-graph. In a
  `git clone --shared` of it with `git commit-graph write --reachable` (15 s, once), the same
  query takes 2 ms. The rest, 11 workspaces' changes and 11 `git diff`s, is ~0.8 s. Clones that
  have had `git gc`/`git maintenance` have a commit-graph; a fresh `git clone` doesn't.
- **`@live`'s first access is slow on a fresh mount: 5.8 s, and the view is complete only after
  ~16 s.** Opening `@live/n` resumes the three workspaces and makes their live trees one after
  another (the log shows the workspaces resumed 5 s apart), each a `git add -A` on a copy of the
  index through a workspace with nothing cached and no prewarm, like a cold `git status` without
  prewarm (4.1 s on Chromium, 2026-10-25). The first access returns at the 5 s wake limit with
  the members made so far. Once made, an edit shows in ~4 s (the 2 s quiet period, then ~2 s:
  the member's `git add -A` with warm caches, the merge, up to 50 ms of polling), and a view that
  rested catches up in ~1 s at its first access.
- **Views are read like a snapshot without prewarm** (2026-10-25's prototype numbers: find
  2.7 s, Claude grep 8.1 s, rg 3.2 s cold): first reads pay for metadata the prewarm would have
  loaded. Warm, `@committed` matches `@HEAD` except find (720 vs 350 ms). Warm `@live` rg is
  1.4 s vs 0.4 s, likely because its entries live only 1 s in the kernel (`LIVE_TTL`), so a warm
  run asks the daemon again (not verified). Its daemon held 260 MB, with the three workspaces the view opened.
- `@committed` itself is cheap: made and merged (three members, one conflict) in under 0.8 s,
  less than opening a snapshot; a commit shows in it in 0.6-0.75 s; a resting one wakes in 3 ms,
  17 ms when a commit came meanwhile.
- Moves cost what git's rebase costs: in a workspace as natively in a full checkout (1.9 vs
  1.9-2.0 s clean; 4.8-5.0 vs 5.1-5.3 s with `--autostash`, which on Chromium is ~3 s by itself);
  without a workspace 0.11 s, near `git replay`'s 0.08 s.
- A trial merge is ~2x native (3.8 vs 1.6-2.1 s): opening the new workspace (~1 s), then git's
  merge in it, through the mount, while the new workspace's metadata prewarm (2.9 s) runs. `-w`
  doubles it again (7.2-8.0 s), copying each source's uncommitted state; one earlier run's first
  `-w` took 12.2 s, where the log shows the two sources being opened in this mount first
  (resumed 4 s apart). Not broken down further.
- The landing check is cheap (56-73 ms), recorded or not.

## 2026-11-17, views performance and commit-graph

Same machine, clone and command as the section above (`bench/tree.sh ~/work/bench/chromium
PermissionRequestManager`), before (main at a0b1f64, re-run today) and after four changes:

- `@live` makes its members' live trees side by side (at most 4 at once) instead of one after
  another;
- views are walked by the metadata prewarm when they open, as snapshots are (cold runs now start
  once it is done, as for `@HEAD`; the new column "prewarmed" is from the first access);
- `@live`'s entries and attributes are cached long, as `@committed`'s (they were cached 1 s);
- the mount daemon keeps the commit-graph current, at the lowest priority: git's own `git
  maintenance run --task=commit-graph --auto`, which writes it with `git commit-graph write
  --reachable --split` once 100 commits are missing. (Measured with an earlier form that ran
  that write itself when a branch tip was missing; the write is the same.) **The bench clone has
  had a commit-graph since this run** (written by gitfold at a mount, 15.4 s, 125 MB, 2.18M
  commits): later baselines of commit walks on it are with one.

The views rows were measured without a commit-graph first (its upkeep turned off), then all
again with it: they agreed within a few %, the second shown. ms, first / repeat:

| | before | after |
|---|---:|---:|
| `@committed/n` first access (made, merged) | 785-795 | 776-790 |
| `@committed/n` prewarm done (from the first access) | none | 1856-1908 |
| `@committed/n` find, cold / warm | 2876 / 748 | 352 / 356 |
| `@committed/n` Claude grep | 9039 / 4618 | 5483 / 4141 |
| `@committed/n` rg | 3682 / 432 | 2866 / 353 |
| `@committed/n` reads | 94 / 29 | 60 / 30 |
| `@live/n` first access | 5779-5802 | 5777-5793 |
| `@live/n` complete (all three edits shown) | 16058-16571 | 6198-6287 |
| `@live/n` prewarm done | none | 7275-7331 |
| `@live/n` find | 2820 / 766 | 353 / 361 |
| `@live/n` Claude grep | 8856 / 5304 | 5495 / 4149 |
| `@live/n` rg | 3583 / 1410 | 2869 / 359 |
| `@live/n` reads | 91 / 28 | 56 / 29 |
| daemon RSS, `@committed` / `@live` runs | 85 / 262 MB | 146 / 320 MB |
| `@live` resting, nothing changed, first access | 347, 4 | 3, 3 |
| `@live` resting, an edit meanwhile, first access | 1066, 972 | 1072, 993 |
| `gitfold changes -- AUTHORS` | 9043 / 9038 | 829 / 819 |
| `gitfold changes -- docs` | 9047 / 9056 | 836 / 809 |

`@HEAD`, refresh, the other rest rows, trial merges, moves and the landing check are unchanged
(within noise): `@HEAD` find 349-353, rg 2606-2638 / 402-427; an edit shows in `@live` in
3.99-4.05 s, a commit in `@committed` in 0.6-0.7 s; `branch t --from a --from c` 3.8 s;
`parent u2 --update` 1.9 s clean, 4.8-4.9 s dirty; landing 56-77 ms. The commit-graph doesn't
speed those: they are dominated by worktree work, not commit walks.

Notes:

- **The 1 s TTL was the cause of slow warm `@live` reads, verified:** a dedicated mount (`n` and
  one child with a workspace, `@live/n` complete, then rg once cold and 1 or 3 times warm, op
  counts from the daemon at unmount, the difference per warm run): before, each warm rg cost
  278k lookups (and 1.4 s, 0.8-0.9 s when run back to back within the second); after, 0 lookups,
  as `@committed` (0 before and after), and 0.35 s. A resting view still wakes on the next path
  from above it (the kernel forgets its root's entry when it rests, as for `@committed`) and on
  any listing in it.
- **`@live` complete: 16 s to 6.2 s**, the three live trees made at once (each `git add -A`
  through a workspace with nothing cached takes ~5 s alone, a little more side by side). The
  first access still returns at the 5 s wake limit (5.8 s, the tips' merge included): the
  slowest live tree takes longer than that.
- **Cold reads in views now match `@HEAD`'s** (find 0.35 s vs 2.8-2.9 s): the walk loads the
  metadata, 1.9 s after `@committed`'s first access, 7.3 s after `@live`'s (measured with its
  walk waiting for the live trees; it now starts once they are in). The cost: the daemon holds
  the walked nodes, ~60 MB more for a Chromium-sized view. A view is walked once, when it opens;
  not when it wakes, and not for what a refresh changed (the kernel was told to forget those
  paths; reading them loads them again).
- **`changes -- PATH`: 9.0 s to 0.83 s.** The commit-graph write took 15.4 s at mount (nice 19,
  idle I/O class), in the background; an incremental one (`--split`, a branch moved) takes
  0.14 s. Requests never wait for it.

## 2026-11-18, conflict notices

`bench/notices.sh ~/work/bench/chromium /tmp/gf-v041/target/release/gitfold` (the second argument
a v0.4.1 build, for the idle row), same machine as above, release build of feat/conflict-notices
with one debug line added (`conflict notices: <branch> at <tip>: checked in <time>`, the
notices thread's time per step). It mounts the clone and makes, at HEAD: `p` with children `a`
and `b`; `x` and `s1`..`s6` without a parent (siblings under the root), `s1` with children `s1a`,
`s1b`: 12 workspaces (13 open, with the clone's own `bench-ws`), each with one commit and one
uncommitted edit on Markdown files of its own. Commits are made without a checkout (a temporary
index, `commit-tree`, `update-ref`), timed from the ref update; a notice is timed until its file
is in the inbox folder (polled every 10 ms). Each commit is on a new file (a conflict told once
isn't told again). Cold = the first commit on a fresh mount, warm = the median of the next 4; two
full runs, which agreed within a few %, the second shown. ms:

| what | cold | warm |
|---|---:|---:|
| 1. `a` commits a line on a file `b` changed uncommitted: until in `b`'s inbox | 2310 | 1932 |
| same, `a`'s inbox (the committer) | 2317 | 1938 |
| same, `p`'s inbox (where they land) | 2323 | 1944 |
| the check (notices thread) | 1580 | 986 |
| 2. `a` commits a file no one else changed: until checked (no messages) | | 946 |
| the check | | 13 |
| 3. `x` (no parent) commits, 12 workspaces related, no overlap: until checked | | 961 |
| the check | | 33 |
| same, `s3` edits the file uncommitted: until in `s3`'s inbox | | 1962 |
| the check | | 999 |

4. Idle, nothing changing, 12 workspaces open: the daemon's CPU (user + system, its git children
included) in 60 s: this build 190-220 ms (four measurements over two runs), v0.4.1 170-190 ms
(two), at 10 ms tick resolution.

Notes:

- **A notice arrives ~2 s after the commit; the check is a live tree.** The sync thread polls the
  tip every second (up to 1 s before the step is seen: the 930-960 ms of the no-overlap rows,
  check included), then the check: ~1 s warm, 1.6 s for the first one on a fresh mount, nearly
  all of it the other workspace's live tree (`git add -A` through the mount, as `@live` makes
  it). The three messages are written within 15 ms of each other.
- **What no one meets costs nothing:** 13 ms with 2 related workspaces, 33 ms with 12 (the
  stored-changes prefilter, a merge base and one `git diff` of the committed paths per
  workspace, serially: ~2 ms each). No live tree is made, no merge run. The serial `git diff` per
  candidate isn't worth parallelising at this size.
- **The commit path costs nothing while idle:** within tick noise of v0.4.1 (a difference of at
  most ~30 ms of CPU a minute with 12 workspaces).
- **Case 3 stands for a commit on the main branch too.** It commits on `x`, a branch without a
  parent, because the bench clone's checkout is on main and isn't moved; a main branch commit
  is checked against the same set (main's view, the branches without a parent and what is
  built on them), so it costs the same.

## 2026-11-20, Linux kernel builds, and readdir offsets

`bench/kbuild.sh` on the Linux kernel (21a7f44fd076, 97,203 files) in a native `git worktree`
and in a gitfold workspace of the same commit, same ext4 disk, 24 threads, GCC 15.3 from `nix
develop nixpkgs#linux`; `allmodconfig` with `WERROR` and `RUST` off. One run each (the no-op
two, alternating), seconds:

| | native | gitfold |
|---|---:|---:|
| new worktree / workspace | 3.5 (1.8 GB) | 0.19 (nothing) |
| `defconfig` full build | 103.0 | 107.2 (+4%) |
| `defconfig` no-op | 1.53 | 1.64 (+7%) |
| `defconfig` incremental (`kernel/fork.c` touched) | 11.0 | 14.2 (+29%) |
| `defconfig` `git status` after | 0.28 | 0.13 |
| `allmodconfig` full build | 1,523 | 1,562 (+2.5%) |
| `allmodconfig` no-op | 24.0 | 25.2 (+5%) |
| `allmodconfig` incremental | 54.8 | 60.8 (+11%) |
| `allmodconfig` `git status` after | 0.25 | 0.20 |
| `allmodconfig` disk after | 13 GB | 12 GB (upper) |

Notes:

- **Compiling barely notices gitfold; linking does.** Full builds are CPU-bound and sources
  read from the object store keep up (+2.5-4%). Incremental builds are mostly relinking
  `vmlinux` (240 MB with `allmodconfig`), written through FUSE: +11-29%, as with cargo (see
  "builds in a workspace").
- **Disk:** the workspace stores the build output only; with `allmodconfig` its 11 GB of objects
  dwarf the 1.8 GB checkout a worktree adds.
- **The first `allmodconfig` builds in a workspace failed**, twice, at the module link
  (`No rule to make target 'drivers/rtc/rtc-pcf8563.ko'`), the file make needed being there.
  make reads a directory lazily while parallel jobs create and delete temporary files in it;
  readdir offsets were entry positions, so each name removed before the reader's position made
  it skip an unrelated one. `tests/readdir-stable.pl` reproduces it in under a second (100
  entries missing of 2,900 after deleting 100 already read; 100 seen twice after creating 100
  that sort first). Offsets are now name hashes (`src/fs/offsets.rs`); the `allmodconfig` full
  build above is with that fix. Its no-op and incremental rows were measured before it, on the
  tree the failed build left and a later one completed; the fix changes a listing's cost by
  microseconds (below).
- **Listing cost of the fix** (`cargo test --release offsets::tests::bench -- --ignored
  --nocapture`, old vs new): building a 7,500-entry listing 374 → 296 µs (hashes sort faster
  than names; foldhash 1.6 ns a name, FNV-1a and SipHash ~6), serving all its pages 2.1 → 9.4
  µs (a binary search per page instead of an index).
- **On NixOS,** `nix develop nixpkgs#linux` exports the package's `modules` output path as an
  environment variable; make then passes the kernel's own 381 KB `modules` list to every
  command, past Linux's 128 KiB per string (`Argument list too long` at the module link).
  `bench/kbuild.sh` unsets it.

## 2026-12-02, re-measurement after the base-move and request-parking changes

Three changes to how workspaces wait on their lock preceded this run: a base move no longer
reads files (identical ones are dropped in the background), slow waits are logged, and a busy
workspace parks requests instead of taking every request thread (every handler that can wait on
a workspace's lock goes through one admission step). Release build of `workspace-admission`
(c77a28f), same machine and clones as before. The machine ran slower than before, natively too
(CPU governor `powersave`); compare each gitfold figure with the native one beside it, not with
an older date.

`GF_WAIT_PREWARM=1 bench/bench.sh ~/work/bench/chromium PermissionRequestManager`, and
`GF_TARGET=bench-ws` for a workspace. ms, first run / repeat (2026-11-17 in brackets); native
from the snapshot run:

| cmd         | native      | snapshot                    | workspace                   |
|-------------|-------------|-----------------------------|-----------------------------|
| open        |             | 958 (882)                   | 774 (906)                   |
| prewarm     |             | 690 (703)                   | 1111 (1153)                 |
| find        | 615 / 569   | 451 / 443 (350 / 348)       | 443 / 446 (351 / 353)       |
| Claude grep | 5511 / 4483 | 5258 / 4373 (7142 / 4187)   | 5528 / 4397 (5685 / 4167)   |
| rg          | 410 / 411   | 2355 / 440 (2624 / 407)     | 2678 / 431 (2960 / 412)     |
| git status  | 878 / 877   | 935 / 748 (881 / 697)       | 971 / 766 (944 / 714)       |

Native repeats were 474 (find), 4228 (Claude grep), 362 (rg) and 855 (git status) on 2026-11-17.
Against each run's own native repeat, the ratios held: warm find 0.78-0.79 (0.74), Claude grep
0.98-0.99 (0.99), rg 1.07-1.11 (1.12-1.14), git status 0.85-0.87 (0.82-0.84). Daemon anonymous
memory after the warm runs: snapshot 66, 77, 229 and 66 MB, workspace 127, 136, 292 and 127 MB
(as before).

The other scripts (last run in brackets):

- **`bench/writes.sh ~/work/spark`** (2026-10-26): untar 2966 / 2854 (2997 / 2801), `rm -r`
  1145 / 1147 (1234 / 1231), 1 GiB file 505 / 469 (772 / 711; native 397 → 148 ms on this disk),
  `cp -r sql/` 1637 / 1672 (1810 / 1832), appends 124 / 53 (114 / 43). Writes go through the
  admission step; a write's data is copied only when it is parked.
- **`bench/tree.sh`** (2026-11-17; views as after that day's "views performance" fixes): warm
  `@live` find 444 (361) and rg 391 (359), as native slowed; `@committed` refresh 273 / 600 ms
  (596 / 755); a resting `@live` with an edit 1166 / 1100 (1081 / 988), a resting `@committed`
  with a commit 21 / 20 ms (17 / 17); trial merges 3724 / 3818 (3816 / 3748); `parent --update` of a
  clean workspace 1998 / 2063 (1946 / 1944; native `git rebase` 1991 / 2017, was 1969 / 1936).
  Faster through other work since: `parent --update` without a workspace 16 / 15 ms (112 / 107),
  the landing check 36 / 17 ms (72 / 56), `changes -- AUTHORS` 730 / 737 ms (829 / 819).
- **`bench/notices.sh`** (2026-11-18), the run with `main`'s build for the idle row: a notice in
  the uncommitted side's inbox 2345 cold / 1934 warm (2310 / 1932), the check 1500 / 1008
  (1580 / 986); a commit touching no one's work 944 (946); 12 related workspaces 970 / 37
  (961 / 33). Idle CPU, 12 workspaces open, 60 s: 270 and 290 ms; `main` (ce5e960, without
  request parking) 280 ms in the same run (2026-11-18: 190-220 ms). Parking costs nothing idle;
  the rise since predates it, or is the machine.
- **`bench/opens.sh ~/work/spark ~/work/bench/chromium`** (2026-11-14), cold / warm, no-open:
  spark rg 175 / 37 (201 / 37), tar 1579 / 339 (1585 / 311); Chromium rg 3277 / 423 (3757 /
  400), Claude grep 8374 / 4392 (9037 / 4168), tar 28833 / 5371 (29409 / 4827). Cold runs are
  faster; warm ones are up to 11% slower.

Notes:

- **Benchmark scripts fixed on the way.** `writes.sh` had not run since the tests' library
  made its own scratch directory (it needs `NAME`); `opens.sh` cleaned up with a relative path
  from `/`, leaving its `gf-measure` workspace behind. `tree.sh` failed at the trial merges: after
  a commit git (2.54) runs `maintenance run --auto` detached, in the workspace it committed in,
  and the removal right after found it there (in use). `tree.sh` and `notices.sh` now give every
  git they start `maintenance.autoDetach=false` and `gc.auto=0` (in the environment, the
  repository's config left alone); `maintenance.auto` stays on, as gitfold's commit-graph upkeep
  follows it. Users can hit this too, removing a workspace right after a commit: `gitfold remove`
  names the process, and `--wait` waits for it.
- **The Linux kernel builds were not re-run** this time.

## 2026-12-13, decompression off the request threads, 6 request threads

Uncached files of 16 KiB or more now decompress on a pool of one thread per CPU, which
replies; smaller ones still decompress on the request thread. The default request threads
went from one per CPU (24 here) to 6. `bench/threads.sh ~/work/bench/chromium N` (new: a
fresh mount per phase, opens off, prewarm none), ms; "3 at once" are three `rg` in
`@HEAD~1..3` at the same time, fastest to slowest; status is a first `find` and `git status`
in a fresh workspace. Medians of 3 runs (of 2: means, rounded down), per column; runs of
one setup varied by up to 220 ms:

| build, threads           | cold rg | 3 cold rg at once | warm rg | 3 warm rg at once | cold status |
|--------------------------|--------:|------------------:|--------:|------------------:|------------:|
| `main` (00dbdff), 24     |    3052 |         3238-3578 |     507 |         1223-1308 |        5287 |
| `main`, 4                |    3881 |         4595-4848 |     522 |         1172-1225 |        5118 |
| pool, 16 KiB, 4          |    3174 |         3607-3901 |     501 |         1126-1203 |        5133 |
| pool, 16 KiB, 6 (2 runs) |    3010 |         3153-3465 |     529 |         1119-1183 |        5164 |
| pool, 16 KiB, 24         |    3247 |         3659-3972 |     518 |         1224-1321 |        5363 |

The threshold, a first `rg` at 4 threads (medians of 2-3 runs; every file and 256 KiB:
one run): every file on the pool 4130 ms, 4 KiB 3520, 8 KiB 3179, 16 KiB 3174, 64 KiB 3312,
256 KiB 3411, none 3881. A scan is mostly small files: about 530k reads for 4 GB, 8 KB on
average, and 11 s of decompression. Each pool job wakes a sleeping thread, which (we
assume) costs more than decompressing a few KB; so small files stay on the request
threads, and the pool takes the large ones, which used to hold a request thread for their
whole decompression. Request threads beyond what the reads need contend on the kernel's
request queue (one lock per mount), so 24 threads are slower than 6 here, with the pool too.

`bench/threads.sh` again with the final build, single runs: 6 threads 3050 /
3197-3519 / 518 / 1160-1272 / 4542, 24 threads 3226 / 3642-3989 / 532 / 1270-1346 / 4585,
4 threads 3153 / 3641-3916 / 512 / 1097-1185 / 4402 (cold status ran faster on every
thread count in this run).

Reads in views stay on the request threads (a view swap waits for its reads), so a scan
there decompresses every file on the 6: a first `rg` in `@committed/<branch>` (a view of
HEAD; listed first, so it is built) took 3766 / 3636 ms with 6 threads and 3789 / 3626 with
24, against 2907 / 2915 and 3225 / 3198 in `@HEAD` in the same runs. After review fixes (the
pool chosen only for uncached files, view reads off the pool): 6 threads 2888 /
2983-3260 / 504 / 1043-1128 / 4221 and 2907 / 2989-3296 / 496 / 1125-1175 / 4300.

The daemon's unmount log line renames `io_ms` and `max_inflight` to `read_ms` and
`max_reads_pending`: a read now counts until its reply, which for large files waits on the
pool, so the figures aren't comparable with older logs.

## 2026-12-14, the store's tables read without locks

`write_index` held the store's two read locks for a whole index build (70-350 ms on
Chromium). A tree load's writer then waited, and parking_lot queues new readers behind a
waiting writer, so lookups waited for the rest of the build. Tables and file records are
now append-only vectors read without locks (`src/append.rs`). `bench/store.sh` on
Chromium, two runs each:

| build                     | index builds (ms) | anon MB (1 / 4 snapshots) | find during opens | far load (14,925 trees) |
|---------------------------|-------------------|---------------------------|-------------------|-------------------------|
| `main` (91e2873), locked  | 71-75, then 82-86 | 63-64 / 65-66             | 524-585 ms        | 215-271 ms              |
| `boxcar` vectors          | 81-83, then 89-95 | 66-67 / 68                | 456-477 ms        | 107-118 ms              |
| `AppendVec` with `View`s  | 71-76, then 83-87 | 63 / 64-65                | 472-489 ms        | 113-122 ms              |

The first index build is `@HEAD`'s; the next three are `@HEAD~1..3`, opened one by one.
"Find during opens" is a `find` in `@HEAD/chrome` while `@HEAD~20000` (trees not yet
stored) and `@HEAD~1..3` (index builds) open at once. The `boxcar` row comes from the
same steps run by hand, before the script. Opening only nearby snapshots (`@HEAD~4..6`)
showed no stall: a `find` took 452-486 ms with `boxcar` and 454-475 ms on `main`. The
stall needs a load of many new trees beside an index build.

`boxcar` puts a flag in every slot, which grew a file record from 32 to 40 bytes and slowed
the index build by ~10%. Unchecked reads didn't help, so the layout is the likely cost.
`AppendVec` publishes a length instead, and walks read through a `View` taken once.

`malloc_trim`, timed: the idle trimmer's 0.09 ms, a snapshot's 0.06-12 ms (mostly under
5 ms; run on the opens and view threads, never a request thread). Left as is.

`bench/threads.sh 6` with the `boxcar` build: 2592-2646 / 2657-3017 / 451-462 /
957-1004 / 3861-3912, on par with phase 4's runs.

## 2026-12-14, FUSE over io_uring (`--io-uring`)

(Removed again the same day: ARCHITECTURE.md, FUSE, Rejected.)

`bench/threads.sh ~/work/bench/chromium 6`, with `MOUNT_FLAGS` set as listed, on 24 CPUs,
`enable_uring=Y`. Columns: cold-rg / cold-3rg / warm-rg / warm-3rg / cold-status.

First, a ring per request thread, unpinned (6 rings over the 24 CPUs' queues), two runs:
`/dev/fuse` 2646-2649 / 2687-3039 / 458-465 / 951-1026 / 3910-3912; io_uring
3193-3197 / 3500-3938 / 473-479 / 1028-1146 / 3791. With kernel opens on: `/dev/fuse`
3067-3085 / 4052-4373 / 1025-1033 / 2344-2451 / 3928-3961; io_uring 3724-3733 /
4679-5061 / 945-949 / 1979-2064 / 3782-3797. A ring's thread serves four CPUs' requests in
order, from another CPU. Moving every decompression to the pool didn't change that (cold-rg
`/dev/fuse` 3949, io_uring 4625), so the work done inline wasn't the cause. Unpinned
rings per CPU (24) came closer: 2868 / 2895-3191 / 476 / 969-1005 / 3855. Pinned, 2694 /
2641-2947 / 445 / 772-970 / 3861.

As built (a ring per CPU, pinned; threads and processes started through `spawn` get every
CPU back), two runs each:

| `MOUNT_FLAGS`              | cold-rg   | cold-3rg  | warm-rg   | warm-3rg  | cold-status |
|----------------------------|-----------|-----------|-----------|-----------|-------------|
| none                       | 2633-2679 | 2675-3038 | 463-468   | 958-1042  | 3937-3973   |
| `--io-uring`               | 2703-2721 | 2558-2969 | 435-452   | 778-981   | 3828-3848   |
| `--kernel-open`            | 3092-3107 | 3971-4384 | 1033-1034 | 2286-2398 | 3927-3971   |
| `--kernel-open --io-uring` | 3133-3194 | 2700-3972 | 979-989   | 1101-1980 | 3852-3865   |

Three scans at once gain the most: rings spare them the one queue every request thread of
`/dev/fuse` reads from, and kernel opens on add more requests to it. A single first scan
takes 1-3% longer.

A third run, on the final build (`spawn` resets a process's CPUs only when the starting
thread's differ), in the same column order: none 2654 / 2745-3102 / 462 / 986-1054 / 4100;
`--io-uring` 2685 / 2616-2968 / 445 / 833-958 / 3949; `--kernel-open` 3091 / 4016-4338 /
1035 / 2278-2342 / 4048; both 3174 / 3466-3816 / 980 / 1634-1914 / 3970. The single cold
scan now took 1% longer over io_uring, and the rest kept their order.

Again with rings that grow (32 entries to start, up to 1024 while requests are held): none
2698 / 2910-3259 / 467 / 959-1009 / 3944; `--io-uring` 2722 / 2575-2933 / 445 / 803-951 /
3937. The same as with fixed rings: a single cold scan 1% longer, the slowest of three at
once 10% sooner cold and 6% sooner warm.

Memory: each ring entry holds a buffer of `max_write` (1 MiB), so 24 rings of 32 entries
can hold 768 MiB once large reads have touched them all. After three concurrent `rg` the
daemon's anonymous RSS was 424-439 MB over io_uring against 350-731 MB over `/dev/fuse`;
after a second round, 443-465 against 361-396 MB. So rings cost about
70-100 MB here, and could cost more under heavier concurrent reads.

## 2026-12-14, many workspaces at once, against snapshots and native worktrees

What sharing inodes among workspaces could give. Snapshot files already share inodes (one per
blob and mode), so N snapshots stand in for N workspaces that share them. Chromium,
`HEAD~1..N` as workspaces, snapshots or native `git worktree`s, one `rg -j12 -l` (or `find`)
in each at once; 62 GB of RAM, 24 CPUs; one run each. Cold: a fresh mount (native: file
data evicted with `vmtouch -e`); warm: the same scans again. Seconds, fastest-slowest scan;
memory: page-cache growth over the cold `rg`, free memory after it.

N = 3, `rg`:

| | cold | warm | page cache |
|---|---|---|---|
| workspaces, `/dev/fuse` | 8.6 | 0.95-0.97 | +15.4 GB |
| workspaces, `--io-uring` | 7.5 | 0.84-0.93 | +15.5 GB |
| snapshots, `/dev/fuse` | 3.0 | 0.90-0.92 | +5.4 GB |
| snapshots, `--io-uring --kernel-open` | 3.8 | 1.45-1.83 | +5.4 GB |

N = 10, `rg`:

| | cold | warm | page cache, free |
|---|---|---|---|
| native worktrees | 14.3-14.4 | 12.6-13.2 | +24.9 GB, 1.2 GB |
| workspaces, `/dev/fuse` | 31.8-32.1 | 22.1-31.6 | +28.4 GB, 1.5 GB |
| workspaces, `--io-uring` | 24.5-25.0 | 22.2-25.0 | +27.5 GB, 0.8 GB |
| workspaces, `--kernel-open` | 37.6-37.9 | 23.8-38.3 | +29.1 GB, 1.7 GB |
| workspaces, `--io-uring --kernel-open` | 29.4-29.7 | 28.1-30.9 | +28.4 GB, 1.3 GB |
| snapshots, `/dev/fuse` | 5.8 | 2.7-3.0 | +6.9 GB, 25 GB |
| snapshots, `--io-uring` | 5.6 | 2.8-2.9 | +6.8 GB, 24 GB |
| snapshots, `--kernel-open` | 10.6 | 5.4-7.4 | +6.8 GB, 26 GB |
| snapshots, `--io-uring --kernel-open` | 8.6-8.9 | 4.7-5.5 | +6.9 GB, 24 GB |

- Ten workspaces' files don't fit in the page cache, nor do ten native worktrees' (4.1 GB
  each): a warm scan is about as slow as a cold one. Over gitfold a miss costs more (the
  file is decompressed again), so workspaces are about twice as slow as native.
- Shared, the files fit once: warm scans 4-7 times faster than workspaces today, and
  about 2.5 times faster than native, with 22 GB more memory free. Sharing needs kernel opens
  (a write-open must be redirected to a private inode); io_uring brings their cost down
  (warm 4.7-5.5 s against 5.4-7.4 s over `/dev/fuse`).
- `find`, N = 10: cold 4.7-4.8 s on workspaces and 4.0 s on snapshots over `/dev/fuse`
  (4.1-4.2 and 3.9 over io_uring); slab +5.9 GB against +1.9 GB (inodes 5.6M against
  0.9M; dentries stay per path). Warm 0.8-1.1 s everywhere; native 0.62-0.81 s (its
  dentries and inodes can't be dropped without root).
- Creating a native worktree took 17.4-18.5 s.

## 2026-12-14, shared workspace inodes (the default)

Workspaces sharing the inodes of unchanged files (`--no-share-inodes` to turn off), over
`/dev/fuse`, measured on the first version (on fuser 0.18, before review fixes; neither
changes the requests these scans make). Setup as in the entry above (Chromium, 62 GB, 24 CPUs, `--prewarm none`, `rg -j12
-l`). Daemon memory: its anonymous RSS after the cold `rg`.

N = 10 workspaces of `HEAD~1..10`, all at once, three mounts (`/dev/fuse` rows above for
comparison):

| | cold `rg` | warm `rg` | page cache | daemon | cold `find`, slab |
|---|---|---|---|---|---|
| shared (3 runs) | 11.5-12.0 | 5.1-8.0 | +6.7-7.4 GB | 392-683 MB | 4.5-4.6 s, +1.6-2.1 GB |
| `--no-share-inodes` | 32.2-32.5 | 32.6-33.4 | +16.7 GB | 699 MB | 4.8-4.9 s, +5.9 GB |
| snapshots, `--kernel-open` | 10.6-10.7 | 5.9-7.4 | +6.9 GB | 401 MB | 4.1 s, +1.9 GB |
| native worktrees | 14.3-14.4 | 12.6-13.2 | +24.9 GB | | |

One workspace of `HEAD~1`, two runs each (ms; daemon CPU, user and system, in parentheses):

| | cold `rg` | warm `rg` | 3 warm `rg` at once | cold / warm `git status` |
|---|---|---|---|---|
| shared | 3260-3285 | 1008-1056 (5.3-5.7 s) | 2355-2359 | 3163-3272 / 810-849 |
| `--no-share-inodes` | 3271-3299 | 429-511 (0.1-0.6 s) | 809-846 | 3473-3492 / 798-846 |
| `--no-share-inodes --kernel-open` | 3862-3883 | 1074-1130 (5.8-6.3 s) | 2560-2687 | 3492-3575 / 809-849 |

- Ten workspaces now fit in the page cache once, like snapshots: warm scans 4-6 times
  faster than without sharing and about twice as fast as native worktrees.
- The price is the kernel's opens: an open and a release per file read, about 510k per
  `rg`, cost ~11 µs of daemon CPU per pair (5.3-5.7 s per warm `rg`, against 0.1-0.6 s
  without opens). A profile of a toy file system on 2026-12-13 put most of such time in
  the kernel (spinning on the connection's request queue lock), not the handler. `git status`
  doesn't open unchanged files, so it is unaffected.
- Rebased onto `main` (io_uring removed), one run: one workspace's warm `rg` 1.00-1.05 s,
  ten at once 7.3-7.9 s warm.

## 2026-12-15, many workspaces against native worktrees, as merged

On `main` after #100 (980d67d). Chromium, 10 workspaces or `git worktree`s of `HEAD~1..10`
(4.1 GiB of files each; 5.5 GiB on disk per worktree), one scan in each at once; 62 GiB of
RAM, 24 CPUs; `--prewarm none`. Each phase drops caches (`drop_caches`, with sudo), then
runs `find` twice and `rg` twice, so cold `rg` finds inodes and dentries already cached;
it drops caches again before its two `git status`. Inode counts from `/proc/slabinfo`;
slab, page cache (`file`) and memory in use (`memory.current`) are the cgroup's, after the
repeated `rg`, and include the daemon. Run unlimited, then in a `systemd-run --user
--scope` with `MemoryMax` 32 GiB and 16 GiB and no swap. Seconds, fastest-slowest of the
ten.

| | native, 62 GiB | native, 32 GiB | native, 16 GiB | workspaces, 62 / 32 / 16 GiB | `--no-share-inodes`, 62 GiB |
|---|---|---|---|---|---|
| cold `find` | 5.3-5.4 | 5.7-5.8 | 5.3-5.4 | 4.5-4.6 (all three) | 4.7-4.9 |
| warm `find` | 0.62-0.63 | 0.61-0.63 | 0.62-0.63 | 1.05-1.10 (all three) | 1.06-1.07 |
| cold `rg` | 13.7-13.8 | 13.9-14.0 | 13.8-13.9 | 9.8-9.9 (all three) | 25.3-25.4 |
| warm `rg` | 4.2-5.8 | 13.1-13.4 | 13.4-13.6 | 5.1-7.5 / 7.3 / 7.0-7.5 | 9.2-14.3 |
| cold `git status` | 3.2-3.3 | 3.2 | 3.1-3.2 | 45.5 / 44.8 / 9.4 | 45.7-45.8 |
| warm `git status` | 1.34-1.46 | 1.41-1.44 | 1.40-1.44 | 1.71-1.80 (all three) | 1.85-1.89 |
| memory in use | 53.8 GiB | 31.7 GiB | 15.5 GiB | 12.2 / 12.1 / 12.4 GiB | 53.8 GiB |
| page cache | 46.4 GiB | 25.8 GiB | 11.6 GiB | 9.8 GiB (all three) | 46.0 GiB |
| slab | 7.3 GiB | 5.9 GiB | 3.9 GiB | 2.1 GiB (all three) | 6.8 GiB |
| inodes after `rg` | 5.6M ext4 | 4.6M | 3.0M | 1.0M FUSE | 5.5M FUSE |
| daemon `RssAnon` at the end | | | | 139 / 148 / 156 MiB | 1076 MiB |

- Ten native worktrees need 54 GiB to stay cached. With them all cached, a warm native `rg`
  is faster than in workspaces; under 32 or 16 GiB they evict each other and a warm scan
  is as slow as a cold one. Shared workspaces need about 12 GiB and are unaffected by
  either limit.
- A cold `find` creates natively only directory inodes (469k ext4 inodes, 480k dentries):
  `getdents` reports which entries are files. In workspaces, `readdirplus` creates a dentry
  for every entry and an inode for every file, shared across workspaces (1.0M FUSE inodes,
  5.6M dentries).
- Cold `git status` of 45 s: git keeps each file's inode number in the index, and these
  workspaces had last been mounted in the other mode (shared or `--no-share-inodes`), so
  git read every file again. Confirmed on one workspace: the index held the other mode's
  numbers, and the first `git status` after each switch took 31.8 and 33.2 s, against 3.2 s
  with no switch; unshared numbers stay the same across remounts. So 9.4 s (16 GiB) is the
  only clean cold figure for workspaces.
- Native warm `rg` of 12.6-13.2 s in the 2026-12-14 entries, and 12.4-13.7 s in a repeat
  right after #100 merged, came from runs that started with the page cache full of earlier
  runs' files (1.0-1.4 GiB free after each native `rg`): other data evicted native there,
  not the machine's size. In that repeat, the shared daemon's `RssAnon` was 415-489 MiB
  right after ten `rg`s.

## 2026-12-21, a cold workspace open, with file sizes kept on disk

`bench/cold-open.sh` (issue #122). Chromium (476k files at `HEAD`, one 63 GiB pack with a
988 MiB multi-pack index), local NVMe, 24 CPUs, `--prewarm none`: one workspace resumed on a
fresh mount. "cold": the repository's object files evicted from the page cache first
(`COLD=evict`). "sizes kept": `.git/gitfold/.sizes` (12 MiB) as an earlier mount wrote it;
"none kept": deleted first.

| run | open | read from disk | tree objects read | file sizes looked up |
|---|---|---|---|---|
| warm, none kept | 763 ms | 0 | 45,551 | 476,169 |
| cold, none kept | 897 ms | 2270 MiB | 45,553 | 476,179 |
| warm, sizes kept | 762 ms | 0 | 45,552 | 0 |
| cold, sizes kept | 875 ms | 973 MiB | 45,553 | 0 |

- A cold open reads 1.3 GiB less with the sizes kept. What is left is nearly all the
  multi-pack index: in an earlier run without the size lookups, 799 MiB of it and 36 MiB
  of the pack (9,390 pages, the tree objects), against 296,416 pages of the pack with them.
- The lookups are single pages scattered over the pack, about 0.6 per file. NVMe serves
  them in 0.1-0.2 s, so the open times here barely differ; a disk bound by request rate or
  bandwidth pays for each.
- Opens vary by about 100 ms between runs (654-774 ms for the warm ones over four runs).
- A size kept is used only once the pack indexes say the object is there (a load must
  notice one that is gone). On Chromium that reads nothing more from disk, the multi-pack
  index being read for the trees anyway, and costs a cold open 70-90 ms (849 and 877 ms
  with the check, 782 and 795 ms without, in runs right after one another).

## 2026-12-21, tree loads without locks on the store's id maps

2.1M-file monorepo (9 packs, 48 GB, plus a 7 GB alternate) on a network block
device, a private copy of the object store with its own daemon (`--prewarm
none`); workspaces resumed by `stat` of their roots, 5 at once as a terminal
multiplexer restores tabs; cold = `echo 3 > drop_caches` before the mount.

| open | 0.8.0 | 0.8.1 | this |
|---|---:|---:|---:|
| warm, 1 workspace | 4.1 s | 8.8 s | 1.3 s |
| warm, 5 at once | 7.8 s | 18.4 s | 1.2 s |
| cold, 1 workspace | 32.2 s | 11.4 s | 7.7 s |
| cold, 5 at once | 36.1 s | 21.7 s | 10.5 s |

With sizes kept on disk (0.8.1) each file's part of a load got small, and the
loading threads waited on the one lock of each id map (tree and file), whose
tables were rehashed under it as they grew, and on `AppendVec`'s push mutex:
~25% of a warm open's samples in parking_lot's slow paths. Reserving the
tables' room up front instead (no rehash, still one lock) gave 8.1 s / 16.4 s
warm; 64 sharded locks 4.2 s / 4.8 s, still 13.6% in lock slow paths. What is
left of a cold open is reading ~4 GB of tree objects.
