#!/usr/bin/env bash
# Where a cold workspace open goes (issue #122): resumes one workspace on a
# fresh mount, warm, cold, and cold without the file-size lookups, and prints
# for each how long the open took, what the daemon read from disk, and the
# daemon's own split of the tree load ("opened in ...": tree objects against
# file sizes, summed over the threads reading).
#
# What to run:
#   nix develop -c cargo build --release      # or: cargo build --release
#   bench/cold-open.sh <repo>                 # evicts the pack files itself
#   COLD=drop bench/cold-open.sh <repo>       # drops every cache (asks sudo)
#
# Where to run it: on a repository nothing else has mounted (one mount per
# repository), best a private copy. Pages a running daemon keeps mapped
# can't be evicted, so beside a live mount of the same object store the
# "cold" runs are not cold: use COLD=drop then, or a copy of the objects.
#
# What it touches: branch `gf-measure` (made at HEAD unless it exists) and
# its workspace, as the other bench scripts; a mount at
# /tmp/gf-cold-open/mnt. Nothing else in the repository. COLD=evict (the
# default) drops only the repository's object files from the page cache;
# COLD=drop drops the whole machine's, which slows everything else for a
# while.
#
# What to report: the three result lines and the three "opened in" lines.
# The question they answer: of a cold open, how much is the file-size
# lookups (one object header per tracked file)? "cold" against "cold, no
# sizes" says it directly; the "opened in" line of the cold run says it as
# thread time. For a private repository the two cold times and the split are
# enough, without the file counts.
#
# The no-sizes run sets GITFOLD_BENCH_NO_SIZES, which this branch's daemon
# honours: every file then has size 0, so nothing but the open is valid in
# it. The switch is for this measurement only, not for merging.
#
# usage: bench/cold-open.sh <repo> [gitfold binary]
set -uo pipefail
BIN=$(realpath "${2:-$(dirname "$0")/../target/release/gitfold}")
REPO=$(realpath "$1")
COLD=${COLD:-evict}
DIR=/tmp/gf-cold-open; MNT=$DIR/mnt; mkdir -p $MNT
BRANCH=gf-measure
GIT_DIR_=$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir)

# The object directories: the repository's and its alternates'.
objects() {
    echo "$GIT_DIR_/objects"
    local alt=$GIT_DIR_/objects/info/alternates
    [ -f "$alt" ] && grep -v '^#' "$alt"
}

cold() {
    case $COLD in
        drop) sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null ;;
        evict)
            objects | while read -r dir; do
                find "$dir" -type f -print0 | xargs -0 -P 8 -I{} dd if={} iflag=nocache count=0 status=none
            done ;;
        *) echo "COLD must be evict or drop" >&2; exit 2 ;;
    esac
}

# Mounts, opens the workspace, prints the result line and the daemon's.
# $1: label; the rest: environment for the daemon.
run() {
    local label=$1 log=$DIR/${1// /-}.log; shift
    : >"$log"
    env "$@" "$BIN" mount --foreground --prewarm none "$REPO" $MNT >>"$log" 2>&1 & local pid=$!
    for _ in $(seq 1200); do mountpoint -q $MNT && break; sleep 0.05; done
    mountpoint -q $MNT || { echo "no mount after 60 s (log: $log)" >&2; cat "$log" >&2; exit 1; }
    local s; s=$(date +%s%N)
    stat $MNT/$BRANCH >/dev/null
    local ms=$(( ($(date +%s%N) - s) / 1000000 ))
    local read_mb=$(( $(awk '/^read_bytes/ {print $2}' /proc/$pid/io) >> 20 ))
    (cd / && fusermount3 -u $MNT); wait $pid
    [ "$label" = prepare ] && return
    printf '%-16s open %6s ms | read from disk %6s MB\n' "$label" "$ms" "$read_mb"
    grep -h "workspace $BRANCH: opened in" "$log" | sed 's/^.*opened in/                 opened in/'
}

git -C "$REPO" rev-parse -q --verify refs/heads/$BRANCH >/dev/null ||
    git -C "$REPO" branch $BRANCH HEAD || exit 1
run prepare               # creates the workspace, so the next ones resume it
run warm
cold; run cold
cold; run "cold, no sizes" GITFOLD_BENCH_NO_SIZES=1
