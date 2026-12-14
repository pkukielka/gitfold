# Helpers shared by the end-to-end tests. The sourcing script sets BIN (the
# gitfold binary) and NAME (a short name for its scratch directory) first.
#
# - Each run gets its own directory, `/tmp/gf-<NAME>.XXXXXX` (T), so runs and
#   suites can run at once; it is removed at the end unless KEEP=1, and
#   whatever is still mounted below it is unmounted, however the run ends.
# - stdin is /dev/null: a command reading it ends instead of waiting on the
#   terminal or the runner (pipes in a test still feed what they pipe).
# - BIN becomes a wrapper giving every gitfold command GF_TIMEOUT seconds
#   (default 120), so one stuck command fails its check instead of holding
#   up the run; long-lived daemons (`mount_fs`) run REAL_BIN.
# - REPO, MNT and LOG are below T; `R` runs git in REPO.
# - `section NAME FUNCTION` runs a section in a subshell of its own (see
#   there); SECTION=<text> runs only the sections whose name contains it,
#   and PARALLEL=1 runs them all at once (the output kept in order); it is
#   an error if no section matches, unless SECTIONS_RUN_FILE is set: then
#   their number is written there (tests/run.sh checks across suites).
# - A section still running after SECTION_TIMEOUT seconds (default 300;
#   the slowest takes ~30 s) fails, showing what its processes wait on, and
#   is killed (`watchdog`): a hang fails the run instead of holding it up.
#   SECTION_TIMES=<file> appends each section's seconds and name there.
# - MOUNT_FLAGS (word-split) go to every `mount_fs`, before its own: e.g.
#   MOUNT_FLAGS=--no-share-inodes runs the suites without shared inodes.

exec </dev/null
ROOT=$(mktemp -d "/tmp/gf-$NAME.XXXXXX")
T=$ROOT
REPO=$T/repo MNT=$T/mnt LOG=$T/gitfold.log
REAL_BIN=$BIN
BIN=$ROOT/gitfold
# --kill-after: gitfold handles SIGTERM (it unmounts), which can hang too;
# --foreground: Ctrl-C reaches the command, not just the script.
printf '#!/bin/sh\nexec timeout --foreground --kill-after 10 %s "%s" "$@"\n' \
    "${GF_TIMEOUT:-120}" "$REAL_BIN" >"$BIN"
chmod +x "$BIN"

pass() { echo "ok   $*"; }
fail() { echo "FAIL $*"; echo "$*" >>"$ROOT/.fails"; }
fails() { ! "$@"; }
R() { git -C "$REPO" -c user.name=t -c user.email=t@t "$@"; }
check() { # description, command...
    local desc=$1; shift
    if "$@" >/dev/null 2>&1; then pass "$desc"; else fail "$desc"; fi
}
eq() { # description, expected, actual
    if [ "$2" = "$3" ]; then pass "$1"; else fail "$1 (expected '$2', got '$3')"; fi
}

mount_fs() {
    # shellcheck disable=SC2086 # several flags
    "$REAL_BIN" mount --foreground ${MOUNT_FLAGS:-} "$@" "$REPO" "$MNT" >>"$LOG" 2>&1 &
    PID=$!
    for _ in $(seq 100); do mountpoint -q "$MNT" && return; sleep 0.05; done
    echo "mount failed"; cat "$LOG"; exit 1
}
unmount_fs() { # retries: a background prewarm walk keeps the mount busy briefly
    cd /
    for _ in $(seq 20); do fusermount3 -u "$MNT" 2>/dev/null && break; sleep 0.5; done
    wait "$PID" 2>/dev/null
}

# Milliseconds since $1 (a `date +%s%N`).
ms_since() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }

# Stops this shell's background jobs (daemons from mount_fs, sections run
# with PARALLEL=1) and waits for them.
stop_jobs() {
    local jobs
    jobs=$(jobs -p)
    [ -z "$jobs" ] || { kill $jobs 2>/dev/null; wait $jobs 2>/dev/null; }
}

# Unmounts (lazily) every FUSE mount below directory $1.
unmount_below() {
    cd /
    awk -v d="$1/" 'index($2, d) == 1 { print $2 }' /proc/mounts | sort -r |
        while read -r m; do fusermount3 -u -z "$m" 2>/dev/null; done
}

# Fails section $2 (subshell $1) once it ran SECTION_TIMEOUT seconds (default
# 300), so a hung test fails instead of holding up the run: shows what its
# processes wait on, aborts the FUSE connections of its mounts (a request to
# one can't be killed otherwise) and kills them, by PID.
watchdog() {
    local limit=${SECTION_TIMEOUT:-300} ticks=0
    while kill -0 "$1" 2>/dev/null; do
        if [ "$ticks" -ge $((limit * 2)) ]; then
            : >"$T/.timed-out"
            fail "$2: still running after $limit s (SECTION_TIMEOUT); killed. Its processes:"
            local pids
            pids=$(descendants "$1")
            ps -o pid,stat,wchan:30,args -p "$(echo "$1" $pids | tr ' ' ,)" | sed 's/^/     /'
            abort_below "$T"
            kill -9 $pids "$1" 2>/dev/null
            return
        fi
        sleep 0.5
        ticks=$((ticks + 1))
    done
}
descendants() { # of process $1, each on a line
    local child
    for child in $(ps -o pid= --ppid "$1"); do echo "$child"; descendants "$child"; done
}
# Aborts the FUSE connections of the mounts below directory $1 (fusectl).
abort_below() {
    awk -v d="$1/" 'index($5, d) == 1 { split($3, dev, ":"); print dev[2] }' /proc/self/mountinfo |
        while read -r n; do
            { echo 1 >"/sys/fs/fuse/connections/$n/abort"; } 2>/dev/null
        done
}

# Runs function $2 as section $1, unless SECTION is set and $1 doesn't contain
# it: in a subshell, with T, REPO, MNT and LOG of its own and the suite's
# `fixture` run first, and whatever it mounted unmounted after, so sections
# share no state. Failures are counted through a file, across subshells; a
# section that ends early (`set -u`, a failed mount) counts as one. With
# PARALLEL=1, sections run at once; `finish` prints their output in order.
SECTION_N=0
SECTIONS_RUN=0
section() {
    SECTION_N=$((SECTION_N + 1))
    if [ -n "${SECTION:-}" ] && [[ "$1" != *"$SECTION"* ]]; then
        return
    fi
    SECTIONS_RUN=$((SECTIONS_RUN + 1))
    if [ -n "${PARALLEL:-}" ]; then
        run_section "$@" >"$ROOT/$SECTION_N.out" 2>&1 &
    else
        run_section "$@"
    fi
}
run_section() {
    (
        T=$ROOT/$SECTION_N
        REPO=$T/repo MNT=$T/mnt LOG=$T/gitfold.log
        mkdir -p "$MNT" "$REPO"
        trap 'unmount_below "$T"; stop_jobs' EXIT
        echo "== $1"
        # Passing means reaching the end: a section's last command may well
        # be a `wait` for a daemon that exits non-zero.
        ( fixture || { echo "the fixture failed"; exit 1; }; "$2"; exit 0 ) &
        local body=$! started=$SECONDS
        watchdog "$body" "$1" &
        local dog=$!
        # Killed by the watchdog: failed there already.
        wait "$body" 2>/dev/null
        local rc=$?
        [ "$rc" = 0 ] || [ -e "$T/.timed-out" ] || fail "$1: the section ended early (exit $rc)"
        kill "$dog" 2>/dev/null
        wait "$dog" 2>/dev/null
        [ -z "${SECTION_TIMES:-}" ] || echo "$((SECONDS - started)) $1" >>"$SECTION_TIMES"
    )
}

# Ends the run: the summary, the exit code; removes T unless KEEP=1.
finish() {
    if [ -n "${PARALLEL:-}" ]; then
        wait
        for i in $(seq "$SECTION_N"); do [ ! -f "$ROOT/$i.out" ] || cat "$ROOT/$i.out"; done
    fi
    if [ -n "${SECTIONS_RUN_FILE:-}" ]; then
        echo "$SECTIONS_RUN" >"$SECTIONS_RUN_FILE"
    elif [ -n "${SECTION:-}" ] && [ "$SECTION_N" -gt 0 ] && [ "$SECTIONS_RUN" = 0 ]; then
        fail "SECTION=$SECTION matches no section"
    fi
    local n=0
    [ -f "$ROOT/.fails" ] && n=$(wc -l <"$ROOT/.fails")
    echo "== $n failure(s)"
    [ -n "${KEEP:-}" ] && echo "kept $ROOT"
    exit $((n > 0))
}
# Sections still running (PARALLEL=1, an interrupted run) and daemons are
# stopped before anything is removed.
trap 'stop_jobs; unmount_below "$ROOT"; [ -n "${KEEP:-}" ] || rm -rf "$ROOT"' EXIT
