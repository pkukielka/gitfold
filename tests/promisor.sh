#!/usr/bin/env bash
# End-to-end test of partial clones (`--filter=blob:none`): gitfold fetches
# what a tree load finds missing from the promisor remote (src/git/promisor.rs).
# All local: a bare file:// remote that allows filters and raw-SHA wants.
# usage: tests/promisor.sh
# Works below /tmp/gf-promisor.XXXXXX (see tests/lib.sh), removed at the end
# unless KEEP=1.
set -uo pipefail

BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
NAME=promisor
. "$(dirname "$0")/lib.sh"
# Appended to the hooks' sleep durations, so this run finds its own sleeps
# (runs can overlap).
U=$$
# uploadpack.packObjectsHook is read only from protected (global) config.
export HOME=$T/home XDG_CONFIG_HOME=$T/xdg

S() { git -C "$T/seed" -c user.name=t -c user.email=t@t "$@"; }
# A fresh blob:none clone of the remote at $1.
clone() { rm -rf "$1"; git clone -q --no-checkout --filter=blob:none "file://$T/remote.git" "$1"; }
# Objects of revision $1's tree missing from $REPO.
missing() { GIT_NO_LAZY_FETCH=1 R rev-list --objects --missing=print "$1^{tree}" | grep -c '^?'; }
# Fetches the daemon logged.
fetches() { grep -c "fetched .* missing objects" "$LOG"; }
# A mount of $REPO with a fresh log, replacing any (env, GITFOLD_*, passes
# through; arguments are mount options); waits for the previous daemon to
# exit, so the new one mounts.
remount() {
    cd /
    mountpoint -q "$MNT" && "$BIN" unmount "$MNT" >/dev/null 2>&1
    wait "${PID:-}" 2>/dev/null
    : >"$LOG"; mount_fs "$@"
}
hook() { # the server's pack-objects hook: $1 = a script body run before pack-objects
    printf '#!/bin/sh\n%s\nexec "$@"\n' "$1" >"$T/hook"; chmod +x "$T/hook"
    git config --global uploadpack.packObjectsHook "$T/hook"
}
no_hook() { git config --global --unset uploadpack.packObjectsHook; }

mkdir -p "$MNT" "$HOME" "$XDG_CONFIG_HOME"
git init -q "$T/seed"
(cd "$T/seed" && mkdir -p a/b c && for i in $(seq 40); do
    echo "f$i" >a/f$i; echo "g$i" >a/b/g$i; echo "h$i" >c/h$i; done
    # One blob at 4 paths, 3 of them in one repeated subtree.
    for d in d1 d2 d3; do mkdir $d; echo same >$d/same; done; echo same >same)
S add -A; S commit -qm one
# Every blob unique to its commit, so each commit has its own to fetch.
for n in two three four five; do echo "f1 $n" >"$T/seed/a/f1"; echo "c $n" >"$T/seed/c/$n"; S add -A; S commit -qm "$n"; done
git clone -q --bare "$T/seed" "$T/remote.git"
git -C "$T/remote.git" config uploadpack.allowFilter true
git -C "$T/remote.git" config uploadpack.allowAnySHA1InWant true
REPO=$T/repo; clone "$REPO"
R branch -q ws1 HEAD~1; R branch -q ws2 HEAD~4

echo "== opens fetch once"
eq "a blob:none clone misses the blobs" 121 "$(missing HEAD~4)"
remount
eq "a snapshot opens" f1 "$(cat "$MNT/@HEAD~4/a/f1")"
eq "with one fetch" 1 "$(fetches)"
eq "nothing of it missing after" 0 "$(missing HEAD~4)"
eq "a workspace opens" "f1 four" "$(cat "$MNT/ws1/a/f1")"
eq "with one more fetch" 2 "$(fetches)"
eq "git status is clean" "" "$(git -C "$MNT/ws1" status --porcelain)"
eq "a workspace on a fetched commit fetches nothing" 2 "$(cat "$MNT/ws2/a/f1" >/dev/null; fetches)"
SHA=$(R rev-parse HEAD~2)
cat "$MNT/@HEAD~2/a/f1" >/dev/null & P1=$!; cat "$MNT/@$SHA/a/f1" >/dev/null & P2=$!; wait $P1 $P2
eq "two names of one commit opened at once: one fetch" 3 "$(fetches)"

echo "== the sync thread fetches for a branch moved outside"
(cd "$T/seed" && echo six >a/f1 && echo six >c/six); S add -A; S commit -qm six
S push -q "$T/remote.git" HEAD:master
R fetch -q origin
R update-ref refs/heads/ws1 origin/master
TIP=$(R rev-parse ws1)
for _ in $(seq 100); do [ "$(cat "$REPO/.git/gitfold/ws1/base")" = "$TIP" ] && break; sleep 0.1; done
eq "the workspace's base moves to the new tip" "$TIP" "$(cat "$REPO/.git/gitfold/ws1/base")"
eq "its new blobs fetched" 0 "$(missing ws1)"

echo "== a slow fetch holds up only its own tree"
hook 'mkdir "$HOME/slow" 2>/dev/null && sleep 6'
(cat "$MNT/@HEAD~3/c/two" >/dev/null) & SLOW=$!
sleep 0.5
s=$(date +%s%N)
cat "$MNT/@HEAD/c/five" >/dev/null
eq "an open of another commit doesn't wait" yes "$([ "$(ms_since "$s")" -lt 3000 ] && echo yes)"
wait $SLOW; no_hook

echo "== opens run off the request threads"
REPO=$T/offthread; clone "$REPO"
# One request thread: an open (fetching) on it would hold up every other request.
remount --threads 1
eq "a snapshot opens" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
SHA3=$(R rev-parse HEAD~3)
hook 'sleep 5'
s=$(date +%s%N)
cat "$MNT/@HEAD~3/a/f1" >"$T/o1" 2>&1 & P1=$!
cat "$MNT/@$SHA3/a/f2" >"$T/o2" 2>&1 & P2=$!
cat "$MNT/@HEAD~4/a/f3" >"$T/o3" 2>&1 & P3=$!
sleep 0.5
q=$(date +%s%N)
eq "while fetches wait, a read is answered" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "so is a listing" sh -c "ls '$MNT' | grep -q '^@HEAD$'"
check "and a name of no branch" sh -c "LC_ALL=C stat '$MNT/no-such-branch' 2>&1 | grep -q 'No such file'"
eq "at once" yes "$([ "$(ms_since "$q")" -lt 2000 ] && echo yes)"
wait $P1 $P2 $P3
eq "the opens waiting on fetches are answered" "f1 three|f2|f3" "$(cat "$T/o1")|$(cat "$T/o2")|$(cat "$T/o3")"
eq "two names of one commit: one fetch; another commit: its own" 3 "$(fetches)"
eq "the two commits fetched at once" yes "$([ "$(ms_since "$s")" -lt 9000 ] && echo yes)"
hook "sleep 3.13$U"
cat "$MNT/@HEAD~2/a/f1" >"$T/o1" 2>&1 & P1=$!
sleep 1
cd /; fusermount3 -u -z "$MNT"; wait "$PID" 2>/dev/null; wait $P1 2>/dev/null
# The open waiting on it keeps the mount until answered, so the daemon too.
eq "an open waiting on a fetch is answered across an unmount" "f1 four" "$(cat "$T/o1")"
check "the daemon exits only once a fetch running ends: nothing of it left" sh -c "! ps -eo args= | awk '\$1 == \"sleep\" && \$2 == \"3.13$U\"' | grep -q ."
no_hook

echo "== stalls"
export GITFOLD_FETCH_STALL_SECS=2
REPO=$T/stall; clone "$REPO"; remount
hook "sleep 8.71$U"
s=$(date +%s%N)
check "a silent fetch fails the open" fails cat "$MNT/@HEAD/a/f1"
eq "within the stall limit" yes "$([ "$(ms_since "$s")" -lt 7000 ] && echo yes)"
check "logged as made no progress" grep -q "made no progress for 2 s" "$LOG"
check "nothing of it left running" sh -c "! ps -eo args= | awk '\$1 == \"sleep\" && \$2 == \"8.71$U\"' | grep -q ."
REPO=$T/tick; clone "$REPO"
hook 'for i in 1 2 3 4; do echo tick >&2; sleep 1; done'
remount
eq "a fetch that shows progress outlives the limit" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
no_hook; unset GITFOLD_FETCH_STALL_SECS

echo "== a fetch leaves nothing behind"
REPO=$T/leftover; clone "$REPO"; remount
# Started by the server, in the fetch's process group, holding its stderr.
hook "sleep 7.29$U >/dev/null 2>\"/proc/\$PPID/fd/2\" </dev/null &"
eq "a snapshot opens" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "what the fetch started is stopped once it ends" sh -c "! ps -eo args= | awk '\$1 == \"sleep\" && \$2 == \"7.29$U\"' | grep -q ."
hook "sleep 7.31$U >/dev/null 2>&1 </dev/null &"
eq "a second commit opens" "c four" "$(cat "$MNT/@HEAD~1/c/four" 2>&1)"
left=$(ps -eo pid=,args= | awk -v d="7.31$U" '$2 == "sleep" && $3 == d {print $1}')
check "one not holding stderr is left to run (a credential cache daemon)" test -n "$left"
[ -n "$left" ] && kill $left
no_hook

echo "== an unreachable remote, and the backoff"
REPO=$T/unreach; clone "$REPO"
R branch -q u1 HEAD~1; R branch -q s1 HEAD~4
remount
eq "a workspace opens while the remote is there" "f1 two" "$(cat "$MNT/s1/a/f1" 2>&1)"
R remote set-url origin "file://$T/nonexistent.git"   # read by each fetch
errors() { grep ERROR "$LOG" | grep -c "$1"; }
R update-ref refs/heads/s1 HEAD~2   # never fetched
sleep 5
eq "the sync thread's failing fetch: one error in 5 s" 1 "$(errors "workspace s1")"
s=$(date +%s%N)
check "an open fails" fails timeout 60 cat "$MNT/u1/a/f1"
eq "fast" yes "$([ "$(ms_since "$s")" -lt 10000 ] && echo yes)"
check "and leaves no workspace state" test ! -e "$REPO/.git/gitfold/u1"
check "the error names the remote and command" grep -q "fetching .* missing objects from origin: .git fetch origin" "$LOG"
SHA3=$(R rev-parse HEAD~3)
cat "$MNT/@HEAD~3/a/f1" >/dev/null 2>&1 & P1=$!; cat "$MNT/@$SHA3/a/f1" >/dev/null 2>&1 & P2=$!; wait $P1 $P2
eq "two opens of a commit behind a failing fetch: one fetch error" 1 "$(grep ERROR "$LOG" | grep -c "HEAD~3\|$SHA3")"
before=$(grep -c ERROR "$LOG")
for _ in 1 2 3 4; do cat "$MNT/u1/a/f1" 2>/dev/null; done
eq "repeated opens in the backoff log no more errors" "$before" "$(grep -c ERROR "$LOG")"
# Brought by hand, from the real remote: the backoff ends at once.
GIT_NO_LAZY_FETCH=1 R rev-list --objects --missing=print "u1^{tree}" | sed -n 's/^?//p' |
    R -c fetch.negotiationAlgorithm=noop fetch -q "file://$T/remote.git" --no-tags \
        --no-write-fetch-head --filter=blob:none --stdin
eq "fetched by hand, the workspace opens within the backoff" "f1 five" "$(cat "$MNT/u1/a/f1" 2>&1)"
eq "without gitfold fetching" 1 "$(fetches)"

echo "== an unmount doesn't wait for a hanging remote"
REPO=$T/hang; clone "$REPO"; R branch -q h1 HEAD~2
remount
cat "$MNT/h1/a/f1" >/dev/null
hook "sleep 8.37$U"
R update-ref refs/heads/h1 HEAD   # never fetched: the sync thread fetches, and hangs
sleep 1.5
s=$(date +%s%N)
cd /; "$BIN" unmount "$MNT" >/dev/null 2>&1; wait "$PID" 2>/dev/null
eq "the unmount doesn't fetch" yes "$([ "$(ms_since "$s")" -lt 5000 ] && echo yes)"
check "and says why the base stayed" grep -q "base left behind the branch tip at unmount" "$LOG"
no_hook
for _ in $(seq 100); do ps -eo args= | awk -v d="8.37$U" '$1 == "sleep" && $2 == d' | grep -q . || break; sleep 0.1; done

echo "== tree:0 clones"
REPO=$T/tree0; rm -rf "$REPO"
git clone -q --no-checkout --filter=tree:0 "file://$T/remote.git" "$REPO"
remount
eq "a commit whose trees are missing opens" "c five" "$(cat "$MNT/@HEAD~1/c/five" 2>&1)"
eq "with 2 fetches: the trees, then the blobs" 2 "$(fetches)"

echo "== a resumed workspace whose stored base is missing"
REPO=$T/res1; clone "$REPO"; R branch -q rw HEAD~3
remount; cat "$MNT/rw/a/f1" >/dev/null
REPO=$T/res2; clone "$REPO"; R branch -q rw HEAD~1
mkdir -p "$REPO/.git/gitfold"; cp -r "$T/res1/.git/gitfold/rw" "$REPO/.git/gitfold/"
remount
check "it opens" test -f "$MNT/rw/a/f1"
check "resumed" grep -q "workspace rw: resumed" "$LOG"
TIP=$(R rev-parse rw)
for _ in $(seq 100); do [ "$(cat "$REPO/.git/gitfold/rw/base")" = "$TIP" ] && break; sleep 0.1; done
eq "then follows the tip" "$TIP" "$(cat "$REPO/.git/gitfold/rw/base")"
eq "base and tip fetched" 0 "$(( $(missing HEAD~3) + $(missing HEAD~1) ))"
# Its tip moved while unmounted and the remote is gone: the base is enough.
REPO=$T/res1; R update-ref refs/heads/rw HEAD; R remote set-url origin "file://$T/nonexistent.git"
remount
check "with only its tip unfetchable, it opens" test -f "$MNT/rw/a/f1"

echo "== which remote: git's precedence"
REPO=$T/remotes; clone "$REPO"
R config --unset remote.origin.promisor; R config --unset remote.origin.partialclonefilter
R remote set-url origin "file://$T/nonexistent.git"
R remote add aaa "file://$T/nonexistent.git"
R remote add zzz "file://$T/remote.git"; R config remote.zzz.promisor true
R remote add bbb "file://$T/nonexistent.git"; R config remote.bbb.promisor true
remount
eq "the first promisor remote in config order" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "zzz, not aaa or bbb" grep -q "missing objects from zzz" "$LOG"
REPO=$T/filteronly; clone "$REPO"; R config --unset remote.origin.promisor
remount
eq "a remote with only a partialclonefilter" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
REPO=$T/extension; clone "$REPO"
R config --unset remote.origin.promisor; R config --unset remote.origin.partialclonefilter
R config extensions.partialClone origin
remount
eq "extensions.partialClone alone" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
REPO=$T/bare; clone "$REPO"
R config --unset remote.origin.promisor; R config --unset remote.origin.partialclonefilter
R remote set-url origin "file://$T/nonexistent.git"
printf '[remote "q"]\n\turl = file://%s/remote.git\n\tpromisor\n' "$T" >>"$REPO/.git/config"
remount
eq "\`promisor\` without a value is true" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "q" grep -q "missing objects from q" "$LOG"
REPO=$T/tail; clone "$REPO"
R remote set-url origin "file://$T/nonexistent.git"
R remote add other "file://$T/remote.git"; R config remote.other.promisor true
R config core.repositoryformatversion 1; R config extensions.partialClone origin
remount
eq "the extensions.partialClone remote is tried last" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "other, not origin" grep -q "missing objects from other" "$LOG"
echo "== refusals, the next remote, free space"
# A remote without the objects: protocol v2 says "not our ref".
git init -q --bare "$T/empty.git"
git -C "$T/empty.git" config uploadpack.allowFilter true
git -C "$T/empty.git" config uploadpack.allowAnySHA1InWant true
REPO=$T/next; clone "$REPO"
R remote set-url origin "file://$T/empty.git"
R remote add good "file://$T/remote.git"; R config remote.good.promisor true
remount
eq "a first remote without the objects: the next one has them" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
check "fetched from it" grep -q "missing objects from good" "$LOG"
check "the first one's failure logged as a warning" grep -q "WARN.*not our ref.*another promisor remote had them" "$LOG"
REPO=$T/refused; clone "$REPO"
R remote set-url origin "file://$T/empty.git"
R remote add also "file://$T/empty.git"; R config remote.also.promisor true
RUST_LOG=info,gitfold=debug remount
check "refused by every remote: the open fails" fails cat "$MNT/@HEAD/c/five"
check "the error says what the server needs" grep -q "ERROR.*still missing after every promisor remote.*uploadpack.allowAnySHA1InWant" "$LOG"
check "refused again at once" fails cat "$MNT/@HEAD/c/five"
check "for 10 min" grep -q "retried within 600 s" "$LOG"
REPO=$T/mixed; clone "$REPO"
R remote set-url origin "file://$T/empty.git"
R remote add gone "file://$T/nonexistent.git"; R config remote.gone.promisor true
RUST_LOG=info,gitfold=debug remount
check "refused by one remote, unreachable on the other: the open fails" fails cat "$MNT/@HEAD/c/five"
check "refused again at once" fails cat "$MNT/@HEAD/c/five"
check "for the usual 30 s (the other may come back)" grep -q "retried within 30 s" "$LOG"
REPO=$T/full; clone "$REPO"
GITFOLD_FETCH_MIN_FREE_MB=999999999 remount
check "too little free space: the open fails" fails cat "$MNT/@HEAD/c/five"
check "without fetching, saying why" grep -q "not fetching: .* MB free in .*, a fetch needs at least 999999999 MB" "$LOG"
check "no fetch started" sh -c "! grep -q 'fetching .* missing objects from' '$LOG'"

REPO=$T/nopromisor; clone "$REPO"
R config --unset remote.origin.promisor; R config --unset remote.origin.partialclonefilter
remount
check "no promisor remote: the open fails" fails cat "$MNT/@HEAD/c/five"
check "without fetching" sh -c "! grep -q 'fetch' '$LOG'"
eq "the missing objects reported once" 1 "$(grep -c "objects are missing" "$LOG")"
DISTINCT=$(R ls-tree -r HEAD | awk '$2 == "blob" { print $3 }' | sort -u | wc -l)
eq "each missing object once (a repeated subtree walked once)" "$DISTINCT" "$(grep -o "[0-9]* objects are missing" "$LOG" | cut -d" " -f1)"

echo "== a size kept on disk, of an object not there any more"
REPO=$T/kept; clone "$REPO"
remount
eq "a snapshot opens, its blobs fetched" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
cd /; "$BIN" unmount "$MNT" >/dev/null; wait "$PID" 2>/dev/null
check "their sizes kept at unmount" test -s "$REPO/.git/gitfold/.sizes"
cp "$REPO/.git/gitfold/.sizes" "$T/sizes.kept"
# As after a repack that filters them out again.
clone "$REPO"; mkdir -p "$REPO/.git/gitfold"; cp "$T/sizes.kept" "$REPO/.git/gitfold/.sizes"
check "the blobs are gone" test "$(missing HEAD)" -gt 0
remount
eq "the snapshot opens again" "c five" "$(cat "$MNT/@HEAD/c/five" 2>&1)"
eq "with a fetch: a size kept doesn't pass for the object" 1 "$(fetches)"
eq "nothing of it missing after" 0 "$(missing HEAD)"

cd /; "$BIN" unmount "$MNT" >/dev/null; wait "$PID" 2>/dev/null

finish
