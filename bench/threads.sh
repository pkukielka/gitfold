#!/usr/bin/env bash
# How well the request threads keep up: a scan, concurrent scans, and a
# lookup-heavy workspace pass, on a mount with N request threads (default
# flags, prewarm none), a fresh mount per phase. Prints ms:
#   cold-rg      first rg in @HEAD (reads and decompresses every file)
#   cold-3rg     first rg in @HEAD~1..3, at once
#   warm-rg      rg in @HEAD again; warm-3rg: three at once in @HEAD~1..3
#   cold-status  first find + git status in a fresh workspace (lookups),
#                then warm-status, git status again
#   big-reads    an rg in @HEAD~1 while the 3 largest files are read
# usage: bench/threads.sh <repo> <threads>...
#   MOUNT_FLAGS (word-split) go to each mount, e.g. MOUNT_FLAGS=--no-share-inodes
#   (opens off).
set -uo pipefail
# Absolute: the cleanup runs from `/`.
BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
REPO=$(realpath "$1"); shift
MNT=/tmp/gf-threads/mnt; mkdir -p $MNT
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
up() {
    # shellcheck disable=SC2086 # several flags
    $BIN mount --foreground --prewarm none --threads "$t" ${MOUNT_FLAGS:-} "$REPO" $MNT \
        >>/tmp/gf-threads/threads-$t.log 2>&1 & PID=$!
    for _ in $(seq 200); do mountpoint -q $MNT && return; sleep 0.05; done
    # Timing a missing mount would print bogus figures.
    echo "no mount with $t threads after 10 s (log: /tmp/gf-threads/threads-$t.log)" >&2
    kill $PID; exit 1
}
down() { cd /; fusermount3 -u $MNT; wait $PID; }
rg1() { (cd "$1" && s=$(date +%s%N) && rg -j12 -l gitfoldmeasureneedle . </dev/null >/dev/null 2>&1; ms "$s"); }
rg3() { for i in 1 2 3; do rg1 "$MNT/@HEAD~$i" & done | sort -n | tr '\n' ' '; }
status() { (cd $MNT/gf-threads && s=$(date +%s%N) && eval "$1" >/dev/null 2>&1; ms "$s"); }
git -C "$REPO" rev-parse -q --verify HEAD~3 >/dev/null || { echo "needs 4 commits on HEAD" >&2; exit 1; }
git -C "$REPO" branch -f gf-threads HEAD >/dev/null 2>&1
for t in "$@"; do
    up; c3=$(rg3); down
    up; c1=$(rg1 $MNT/@HEAD); w1=$(rg1 $MNT/@HEAD); w3=$(rg3); down
    up
    [ -d $MNT/gf-threads ] || { echo "no workspace gf-threads in the mount" >&2; down; exit 1; }
    cs=$(status 'find . -type f | wc -l && git --no-optional-locks status --porcelain')
    ws=$(status 'git --no-optional-locks status --porcelain')
    mapfile -t big < <(cd $MNT/@HEAD && find . -type f -size +20M -printf '%s %p\n' | sort -rn | head -3 | cut -d' ' -f2-)
    (cd $MNT/@HEAD && for f in "${big[@]}"; do cat "$f" >/dev/null & done; wait) & bp=$!
    br=$(rg1 $MNT/@HEAD~1); wait $bp
    down
    (cd / && $BIN -C "$REPO" remove --force gf-threads >/dev/null 2>&1)
    printf 'threads=%-3s cold-rg %5s | cold-3rg %-16s | warm-rg %4s | warm-3rg %-16s | cold-status %5s warm-status %4s | big-reads %s\n' \
        "$t" "$c1" "$c3" "$w1" "$w3" "$cs" "$ws" "$br"
done
git -C "$REPO" branch -q -D gf-threads 2>/dev/null
