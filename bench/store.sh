#!/usr/bin/env bash
# The store under concurrent snapshot opens, on a fresh mount per phase (6
# request threads, prewarm none). Prints:
#   index   index build of @HEAD, then of @HEAD~1..3 opened one by one (ms,
#           from the daemon log); anon MB after one snapshot and after four
#   race    a find in @HEAD/chrome (ms) while @HEAD~20000 (many trees not
#           yet stored) and @HEAD~1..3 (index builds) open at once, and how
#           long the far load took
# usage: bench/store.sh <repo> [gitfold binary]
set -uo pipefail
BIN=$(realpath "${2:-$(dirname "$0")/../target/release/gitfold}")
REPO=$(realpath "$1")
MNT=/tmp/gf-store/mnt; LOG=/tmp/gf-store/log; mkdir -p $MNT

up() {
    : >$LOG
    $BIN mount --foreground --prewarm none --threads 6 "$REPO" $MNT >>$LOG 2>&1 & PID=$!
    for _ in $(seq 200); do mountpoint -q $MNT && return; sleep 0.05; done
    echo "no mount after 10 s (log: $LOG)" >&2; exit 1
}
down() { cd /; fusermount3 -u $MNT; wait $PID; }
ms() { local s; s=$(date +%s%N); "$@" >/dev/null 2>&1; echo $(( ($(date +%s%N) - s) / 1000000 )); }
anon() { sleep 3; awk '/^Anonymous/ {print int($2 / 1024)}' /proc/$PID/smaps_rollup; }
index_ms() { grep -h "snapshot .* -> " $LOG | sed 's/.*index \([0-9]*\)\.[0-9]*ms.*/\1/' | tr '\n' ' '; }

up
ls $MNT/@HEAD >/dev/null; one=$(anon)
for s in HEAD~1 HEAD~2 HEAD~3; do ls $MNT/@$s >/dev/null; done; four=$(anon)
echo "index  $(index_ms)| anon MB $one / $four"
down

up
ls $MNT/@HEAD >/dev/null
opens=()
for s in HEAD~20000 HEAD~1 HEAD~2 HEAD~3; do ls $MNT/@$s >/dev/null & opens+=($!); done
sleep 0.15
during=$(ms find $MNT/@HEAD/chrome -printf '')
wait "${opens[@]}"
far=$(grep -h "snapshot HEAD~20000" $LOG | sed 's/.*new: \([0-9]*\) trees.*trees \([0-9]*\)\.[0-9]*ms,.*/\1 trees in \2 ms/')
echo "race   find $during ms | far load: $far"
down
