#!/usr/bin/env bash
# What a workspace's open costs with the page cache cold, as after a reboot
# (issue #122), and what the sizes kept on disk (`git::sizes`) save of it:
# resumes one workspace on a fresh mount, warm and cold, with the sizes kept
# and without (the file deleted first). Prints for each how long the open
# took, what the daemon read from disk, and the daemon's own account of the
# tree load ("opened in ...": tree objects read and file sizes looked up in
# the object database, summed over the threads reading).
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
# its workspace, as the other bench scripts; the sizes kept
# (`.git/gitfold/.sizes`: deleted, and written again by each run); a mount
# at /tmp/gf-cold-open/mnt. Nothing else in the repository. COLD=evict (the
# default) drops only the repository's object files and the sizes from the
# page cache; COLD=drop drops the whole machine's, which slows everything
# else for a while.
#
# What to report: the four result lines with their "opened in" lines. For a
# private repository the four open times are enough.
#
# usage: bench/cold-open.sh <repo> [gitfold binary]
set -uo pipefail
BIN=$(realpath "${2:-$(dirname "$0")/../target/release/gitfold}")
REPO=$(realpath "$1")
COLD=${COLD:-evict}
DIR=/tmp/gf-cold-open; MNT=$DIR/mnt; mkdir -p $MNT
BRANCH=gf-measure
GIT_DIR_=$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir)
SIZES=$GIT_DIR_/gitfold/.sizes

# The object directories: the repository's and its alternates'.
objects() {
    echo "$GIT_DIR_/objects"
    local alt=$GIT_DIR_/objects/info/alternates
    [ -f "$alt" ] || return 0
    # Relative ones are relative to the objects directory, as git reads them.
    grep -v '^#' "$alt" | while read -r dir; do
        case $dir in /*) echo "$dir" ;; *) echo "$GIT_DIR_/objects/$dir" ;; esac
    done
}

cold() {
    case $COLD in
        drop) sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null ;;
        evict)
            { objects | while read -r dir; do find "$dir" -type f -print0; done
              [ -f "$SIZES" ] && printf '%s\0' "$SIZES"
            } | xargs -0 -P 8 -I{} dd if={} iflag=nocache count=0 status=none ;;
        *) echo "COLD must be evict or drop" >&2; exit 2 ;;
    esac
}

# Mounts, opens the workspace, prints the result line and the daemon's.
run() {
    local label=$1 log=$DIR/${1//[ ,]/-}.log
    : >"$log"
    "$BIN" mount --foreground --prewarm none "$REPO" $MNT >>"$log" 2>&1 & local pid=$!
    for _ in $(seq 1200); do mountpoint -q $MNT && break; sleep 0.05; done
    mountpoint -q $MNT || { echo "no mount after 60 s (log: $log)" >&2; cat "$log" >&2; exit 1; }
    local s; s=$(date +%s%N)
    stat $MNT/$BRANCH >/dev/null || {
        echo "the workspace didn't open (log: $log)" >&2; cat "$log" >&2
        (cd / && fusermount3 -u $MNT); exit 1; }
    local ms=$(( ($(date +%s%N) - s) / 1000000 ))
    local read_mb=$(( $(awk '/^read_bytes/ {print $2}' /proc/$pid/io) >> 20 ))
    (cd / && fusermount3 -u $MNT); wait $pid
    [ "$label" = prepare ] && return
    printf '%-22s open %6s ms | read from disk %6s MiB\n' "$label" "$ms" "$read_mb"
    grep -h "workspace $BRANCH: opened in" "$log" | sed 's/^.*opened in/                       opened in/'
}

git -C "$REPO" rev-parse -q --verify refs/heads/$BRANCH >/dev/null ||
    git -C "$REPO" branch $BRANCH HEAD || exit 1
# Creates the workspace, and looks every size up: the pages the warm runs
# count on. Its unmount writes the sizes.
rm -f "$SIZES"; run prepare
[ -f "$SIZES" ] || { echo "no sizes kept after a mount ($SIZES): replace refs?" >&2; exit 1; }
echo "sizes kept: $(( $(stat -c %s "$SIZES") >> 20 )) MiB"
# Each run without them writes them at its unmount: the last leaves them for
# the runs with.
rm -f "$SIZES"; run "warm, none kept"
rm -f "$SIZES"; cold; run "cold, none kept"
run "warm, sizes kept"
cold; run "cold, sizes kept"
