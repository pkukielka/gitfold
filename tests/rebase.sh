#!/usr/bin/env bash
# End-to-end test of workspace rebases (the base following the branch tip) with
# git operations that move the branch: commits, merges and rebases with
# conflicts, stash, amend, resets, bisect, external moves.
# usage: tests/rebase.sh
# Works below /tmp/gf-rebase.XXXXXX (see tests/lib.sh), removed at the end
# unless KEEP=1.
set -uo pipefail

BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
NAME=rebase
. "$(dirname "$0")/lib.sh"

W=$MNT/ws
STATE=$REPO/.git/gitfold/ws
G() { git -C "$W" -c user.name=t -c user.email=t@t -c core.editor=true "$@"; }
# Waits until the workspace's base is the branch tip.
wait_base() {
    for _ in $(seq 100); do
        [ "$(cat "$STATE/base" 2>/dev/null)" = "$(R rev-parse ws)" ] && return 0
        sleep 0.1
    done
    return 1
}
# Waits until the base pin is the branch tip: the move sets it last, after
# dropping unchanged files.
wait_pin() {
    for _ in $(seq 100); do
        [ "$(R rev-parse refs/gitfold/ws)" = "$(R rev-parse ws)" ] && return 0
        sleep 0.1
    done
    return 1
}
# The workspace as seen through the mount: names, types, modes, sizes, content.
# Not a directory's size: it tells whether upper holds it, which changes
# without the view changing (made to hold a changed file, removed once empty).
view() {
    (cd "$W" && find . -path ./.git -prune -o -type d -printf '%p %y %m\n' -o \
        -printf '%p %y %m %s\n' | sort &&
        find . -path ./.git -prune -o -type f -print0 | sort -z | xargs -0 md5sum) | md5sum
}
upper_files() { find "$STATE/upper" -type f -o -type l | wc -l; }
# Waits until upper is empty: identical files are dropped after a move, by
# the sync thread, once a second old (see `rebase`).
upper_empty() {
    for _ in $(seq 100); do [ "$(upper_files)" = 0 ] && return 0; sleep 0.1; done
    return 1
}
clean() { [ -z "$(G status --porcelain -uall)" ] && [ -z "$(G diff-files --name-only)" ]; }

mkdir -p "$MNT" "$REPO"
R init -q -b main
(
    cd "$REPO"
    echo a >a.txt; echo b >b.txt; echo del >del.txt
    mkdir -p dir/sub many; echo c >dir/c.txt; echo d >dir/sub/d.txt
    printf '#!/bin/sh\n' >exec.sh; chmod 755 exec.sh; ln -s a.txt link
    for i in $(seq 100); do echo "$i" >"many/f$i.txt"; done
)
R add -A; R commit -qm init
R branch ws
for b in other other2; do # branches whose a.txt conflicts with the workspace's
    R checkout -q -b $b main; echo "$b" >"$REPO/a.txt"; R commit -qam $b
done
R checkout -q main
mount_fs

echo "== commit"
check "workspace opens clean" clean
echo x >>"$W/a.txt"; echo new >"$W/new.txt"; rm "$W/del.txt"; chmod 644 "$W/exec.sh"
G add -A
before=$(stat -c '%i %Y %Z %s %a' "$W/a.txt")
check "commit" G commit -qm one
check "base follows the commit" wait_base
check "upper emptied (committed files dropped)" upper_empty
check "clean by stat alone" clean
eq "dropped file keeps its stat" "$before" "$(stat -c '%i %Y %Z %s %a' "$W/a.txt")"
check "deletion still shown" test ! -e "$W/del.txt"
eq "mode change kept" 644 "$(stat -c %a "$W/exec.sh")"
check "base pinned" wait_pin

echo "== chained commands while rebasing"
bad=0
for i in $(seq 20); do
    echo "$i" >>"$W/b.txt" && G commit -qam "c$i" && clean && [ "$(tail -1 "$W/b.txt")" = "$i" ] ||
        bad=$((bad + 1))
    sleep "0.$((RANDOM % 12))"
done
eq "commit && status && cat, 20 times" 0 "$bad"
check "base follows" wait_base
check "clean after the chain" clean
check "upper empty after the chain" upper_empty

echo "== merge with a conflict"
base=$(cat "$STATE/base")
check "merge conflicts" fails G merge -q other
sleep 1.5
eq "base unchanged while conflicted" "$base" "$(cat "$STATE/base")"
echo resolved >"$W/a.txt"; G add a.txt
check "commit the merge" G commit -q --no-edit
check "base follows the merge" wait_base
check "clean after the merge" clean
eq "resolved content" resolved "$(cat "$W/a.txt")"
eq "merge has two parents" 3 "$(G cat-file -p HEAD | grep -c '^\(parent\|tree\)')"

echo "== merge --abort"
v=$(view)
check "merge conflicts" fails G merge -q other2
check "merge --abort" G merge --abort
check "clean after abort" clean
eq "view unchanged after abort" "$v" "$(view)"

echo "== rebase with a conflict"
# other3: the workspace's tip with a conflicting b.txt, so only "mine" is replayed
R checkout -q -b other3 ws; echo other3 >"$REPO/b.txt"; R commit -qam other3; R checkout -q main
echo mine >"$W/b.txt"; G commit -qam mine; wait_base
check "rebase conflicts" fails G rebase -q other3
sleep 1.5
check "no rebase of the base mid-rebase" test "$(cat "$STATE/base")" = "$(R rev-parse ws)"
echo merged >"$W/b.txt"; G add b.txt
check "rebase --continue" G rebase --continue
check "base follows the rebase" wait_base
check "clean after the rebase" clean
eq "rebased content" merged "$(cat "$W/b.txt")"
check "other3 is an ancestor" G merge-base --is-ancestor other3 HEAD

echo "== rebase --abort"
echo again >"$W/b.txt"; G commit -qam again; wait_base
tip=$(R rev-parse ws); v=$(view)
check "rebase conflicts" fails G rebase -q other2
check "rebase --abort" G rebase --abort
check "clean after abort" clean
eq "tip unchanged" "$tip" "$(R rev-parse ws)"
eq "view unchanged after abort" "$v" "$(view)"

echo "== stash"
echo stashed >>"$W/a.txt"; echo untracked >"$W/u.txt"
check "stash -u" G stash -q -u
check "clean after stash" clean
check "untracked file stashed" test ! -e "$W/u.txt"
check "stash pop" G stash pop -q
eq "stashed change back" stashed "$(tail -1 "$W/a.txt")"
check "untracked file back" test -e "$W/u.txt"
G checkout -q -- a.txt; rm "$W/u.txt"
check "clean after checkout" clean

echo "== amend"
echo amend >>"$W/a.txt"; G commit -qam am1; wait_base
old=$(R rev-parse ws)
check "amend" G commit -q --amend -m am2
check "base follows the amend" wait_base
check "clean after amend" clean
check "pin moved off the replaced commit" wait_pin
check "base is not the replaced commit" test "$(cat "$STATE/base")" != "$old"

echo "== reset --soft (view kept: copies up and whiteouts)"
echo f >"$W/F.txt"; rm "$W/many/f1.txt"; echo changed >"$W/dir/sub/d.txt"
G add -A; G commit -qm addF; wait_base
v=$(view)
check "reset --soft HEAD~2" G reset -q --soft HEAD~2
check "base follows the reset" wait_base
eq "view unchanged by the reset" "$v" "$(view)"
eq "status shows the undone commits" "A  F.txt|M  a.txt|M  dir/sub/d.txt|D  many/f1.txt" \
    "$(G status --porcelain | paste -sd'|')"
check "recommit" G commit -qm recommit
check "base follows" wait_base
check "clean after recommit" clean
check "upper empty again" upper_empty

echo "== reset --hard"
check "reset --hard HEAD~1" G reset -q --hard HEAD~1
check "base follows the reset" wait_base
check "clean after reset --hard" clean
check "file gone with the commit" test ! -e "$W/F.txt"
check "file back with the commit" test -e "$W/many/f1.txt"
eq "content back" d "$(cat "$W/dir/sub/d.txt")"

echo "== directory deleted and recreated (opaque)"
rm -r "$W/many"; mkdir "$W/many"; for i in $(seq 100); do echo "$i" >"$W/many/f$i.txt"; done
echo extra >"$W/many/new.txt"; rm "$W/many/f50.txt"
G add -A; G commit -qm regenerated; wait_base
check "clean after committing it" clean
check "upper empty again" upper_empty
check "deleted file stays deleted" test ! -e "$W/many/f50.txt"
eq "listing" 100 "$(ls "$W/many" | wc -l)"

echo "== type changes (file <-> directory)"
rm -r "$W/dir/sub"; echo file >"$W/dir/sub"; G add -A; G commit -qm sub-file; wait_base
subfile=$(R rev-parse ws); v=$(view)
check "reset --soft over a dir -> file change" G reset -q --soft HEAD~1
check "base follows" wait_base
eq "view keeps the file" "$v" "$(view)"
check "reset --hard back to the directory" G reset -q --hard HEAD
check "base follows" wait_base
check "clean with the directory" clean
v=$(view)
check "reset --soft over a file -> dir change" G reset -q --soft "$subfile"
check "base follows" wait_base
eq "view keeps the directory" "$v" "$(view)"
check "directory listing intact" test -f "$W/dir/sub/d.txt"
check "reset --hard to the file" G reset -q --hard HEAD
check "base follows" wait_base
check "clean with the file" clean
eq "file content" file "$(cat "$W/dir/sub")"

echo "== rebase retried after a failed copy-up"
rm -f "$W/dir/sub"; mkdir "$W/dir/sub"; for f in d e g; do echo $f >"$W/dir/sub/$f.txt"; done
G add -A; G commit -qm sub-dir; wait_base
rm -r "$W/dir/sub"; echo file >"$W/dir/sub"; G add -A; G commit -qm sub-file-2; wait_base
x=$(R rev-parse ws)
G reset -q --hard HEAD~1; wait_base
sleep 4                                # git's rewritten files dropped: lower again
v=$(view)
chmod 555 "$STATE/tmp"                 # copy-ups fail
R update-ref refs/heads/ws "$x"        # dir/sub becomes a file in the base
sleep 1.5
check "rebase failed and was logged" grep -q "copying up dir/sub" "$LOG"
chmod 755 "$STATE/tmp"
check "rebase succeeds on retry" wait_base
unmount_fs; mount_fs; ls "$W" >/dev/null
eq "view intact after the failed attempt (remounted)" "$v" "$(view)"
G reset -q --hard "$x"; wait_base
sed -i '/copying up dir\/sub/d' "$LOG"  # expected error, not for the final check

echo "== bisect"
base=$(cat "$STATE/base")
check "bisect start" G bisect start HEAD HEAD~3
sleep 1.5
eq "base unchanged while bisecting" "$base" "$(cat "$STATE/base")"
check "bisect reset" G bisect reset
check "clean after bisect" clean

echo "== branch moved from outside"
v=$(view); tip=$(R rev-parse ws)
R update-ref refs/heads/ws ws~1
check "base follows the external move" wait_base
eq "view unchanged" "$v" "$(view)"
check "status shows the difference" test -n "$(G status --porcelain)"
G reset -q --soft "$tip"; wait_base
check "clean after moving back" clean

echo "== branch being rebased in another worktree"
R checkout -q -b busy main; echo busy >"$REPO/a.txt"; R commit -qam busy
R rebase -q other >/dev/null 2>&1
check "main worktree mid-rebase (detached)" test -d "$REPO/.git/rebase-merge"
check "branch refused while being rebased" test ! -e "$MNT/busy"
R rebase --abort; R checkout -q main

echo "== stale opaque marker over a file (crash residue)"
mkdir "$W/stale"; echo s >"$W/stale/x"; G add -A; G commit -qm stale-dir; wait_base
rm -r "$W/stale"; echo file >"$W/stale"   # a file where the directory was
unmount_fs
printf 'Ostale\0' >>"$STATE/markers"      # as if a crash in rmdir left the marker
mount_fs; ls "$W" >/dev/null
echo y >>"$W/a.txt"; G commit -qm other a.txt   # the base keeps the directory
check "rebase not blocked by the stale marker" wait_base
eq "file content" file "$(cat "$W/stale")"
G add -A; G commit -qm stale-file; wait_base
check "clean" clean

echo "== persistence"
echo x >>"$W/b.txt"; G commit -qam last
unmount_fs; mount_fs        # likely before the poll: rebased after the remount
ls "$W" >/dev/null         # opens the workspace
check "base follows after remount" wait_base
st=$(stat -c '%i %Y %Z %s' "$W/a.txt")
check "clean after remount" clean
unmount_fs; mount_fs
eq "stamps survive remount" "$st" "$(stat -c '%i %Y %Z %s' "$W/a.txt")"
check "clean after second remount" clean
check "no sync errors logged" sh -c "! grep -q 'moving the base' '$LOG'"

echo "== directories left empty by dropped files leave upper"
upper_dirs() { (cd "$STATE/upper" && find . -mindepth 1 -type d | sort | paste -sd' '); }
# Waits until upper holds just the directories $1.
upper_dirs_are() {
    for _ in $(seq 100); do [ "$(upper_dirs)" = "$1" ] && return 0; sleep 0.1; done
    return 1
}
um=$(umask); umask 022                    # the mode upper directories have: 755
mkdir -p "$W/p/q/r" "$W/p/q/s" "$W/k/own" "$W/m"   # k/own: empty, the user's (not git's)
echo 1 >"$W/p/q/r/f.txt"; echo 1 >"$W/p/q/s/g.txt"; echo 1 >"$W/k/f.txt"; echo 1 >"$W/m/f.txt"
echo x >>"$W/many/f2.txt"
chmod 750 "$W/m"
G add -A; G commit -qm dirs
check "base follows" wait_base
check "the committed files dropped" upper_empty
check "their directories too, but the user's and a chmod's" upper_dirs_are "./k ./k/own ./m"
eq "shown as before" "1 1 1" "$(cat "$W/p/q/r/f.txt" "$W/k/f.txt" "$W/m/f.txt" | paste -sd' ')"
check "the user's directory still there" test -d "$W/k/own"
# Not the constant time of a directory never changed (2020-01-01) again: a
# listing cached at that time, before its new names, would be trusted.
real_time() { [ "$(stat -c %Y "$1")" -gt 1600000000 ]; }
unmount_fs; mount_fs; ls "$W" >/dev/null   # what it shows now, not what the kernel kept
check "a directory gone from upper keeps a real time" real_time "$W/p/q/r"
check "and the one it was in" real_time "$W/p"
eq "the mode kept" 750 "$(stat -c %a "$W/m")"
check "clean" clean
# Left by an older gitfold, or by files removed since: gone once a mount. An
# empty directory that replaced the base's (opaque) hides its files: kept.
chmod 755 "$W/m"; rm -r "$W/many"; mkdir "$W/many"
unmount_fs
mkdir -p "$STATE/upper/p/q" "$STATE/upper/m"; at=$(stat -c %y "$STATE/upper")
mount_fs; ls "$W" >/dev/null
check "empty directories over the base's removed" upper_dirs_are "./k ./k/own ./many"
sleep 0.5                                  # the time is set back after each removal
eq "with no change to show for it (upper's time)" "$at" "$(stat -c %y "$STATE/upper")"
eq "the replaced directory still empty" "" "$(ls "$W/many")"
check "the others as before" test -f "$W/m/f.txt" -a -f "$W/p/q/r/f.txt" -a -d "$W/k/own"
rmdir "$W/k/own" "$W/many"; G checkout -q -- many
check "clean" clean
umask "$um"

echo "== a directory replaced by a symlink: nothing dropped through it"
# A file rewritten as the base has it waits to be dropped; its directory then
# becomes a symlink to one outside, holding a file just like the base's.
mkdir -p "$T/outside/r"; cp -p "$W/p/q/r/f.txt" "$T/outside/r/f.txt"
echo 1 >"$W/p/q/r/f.txt"
rm -r "$W/p/q"; ln -s "$T/outside" "$W/p/q"
sleep 4                                    # a drop pass or two
check "the file outside still there" test -f "$T/outside/r/f.txt"
check "and its directory" test -d "$T/outside/r"
rm "$W/p/q"; G checkout -q -- p
check "clean" clean

echo "== a large move: the workspace answers while identical files are dropped"
R branch big
BW=$MNT/big BS=$REPO/.git/gitfold/big
BG() { git -C "$BW" -c user.name=t -c user.email=t@t "$@"; }
big_base() { [ "$(cat "$BS/base" 2>/dev/null)" = "$(R rev-parse big)" ]; }
in_upper() { find "$BS/upper/$1" -type f 2>/dev/null | wc -l; }
# Each comparison of an upper file with the base's takes 5 ms (as a large
# file's would): the 400 files a commit leaves take 2 s to drop.
unmount_fs
GITFOLD_TEST_HASH_DELAY_MS=5 mount_fs
mkdir "$BW/bulk"; for i in $(seq 400); do echo "$i" >"$BW/bulk/f$i"; done
BG add -A
BG commit -qm bulk &
commit=$!
# Creates take the exclusive lock, and always reach the daemon.
slowest=0
for i in $(seq 40); do
    t0=$(date +%s%N); echo "$i" >"$BW/probe$i"; t1=$(date +%s%N)
    took=$(((t1 - t0) / 1000000)); [ "$took" -le "$slowest" ] || slowest=$took
    sleep 0.1
done
wait $commit
check "base follows" big_base
check "creates there meanwhile never waited 500 ms (slowest: $slowest ms)" test "$slowest" -lt 500
for _ in $(seq 100); do [ "$(in_upper bulk)" = 0 ] && break; sleep 0.1; done
eq "the committed files dropped" 0 "$(in_upper bulk)"
eq "content shown" 7 "$(cat "$BW/bulk/f7")"
rm "$BW"/probe*

echo "== files left to drop: kept across a crash"
unmount_fs
GITFOLD_TEST_HASH_DELAY_MS=50 mount_fs      # 400 files: 20 s to drop
mkdir "$BW/bulk2"; for i in $(seq 400); do echo "$i" >"$BW/bulk2/f$i"; done
BG add -A; BG commit -qm bulk2
for _ in $(seq 100); do big_base && break; sleep 0.1; done
check "base follows" big_base
check "the files to drop queued" test -s "$BS/drops"
kill -9 $PID; wait $PID 2>/dev/null
fusermount3 -u "$MNT"
mount_fs; ls "$BW" >/dev/null
for _ in $(seq 100); do [ "$(in_upper bulk2)" = 0 ] && break; sleep 0.1; done
eq "dropped after the remount" 0 "$(in_upper bulk2)"
check "and the queue gone" test ! -e "$BS/drops"
eq "content shown" 9 "$(cat "$BW/bulk2/f9")"
check "clean" sh -c "[ -z \"\$(git -C '$BW' status --porcelain)\" ]"

echo "== a long hold of a workspace is logged"
unmount_fs
from=$(wc -l <"$LOG")
logged() { tail -n +"$((from + 1))" "$LOG" | grep -q "$1"; }   # since this section
GITFOLD_TEST_MOVE_DELAY_MS=6000 mount_fs   # a move holds the lock 6 s longer
echo w >>"$BW/bulk/f1"; BG commit -qam slow
sleep 2                                    # the move started (polled every second)
echo p >"$BW/probe"                        # a create: waits for it, 4 s or more
for _ in $(seq 100); do big_base && break; sleep 0.1; done
check "a wait over a second logged" logged "workspace big: a request waited [0-9.]* s for the workspace"
check "the move's phases logged" logged "workspace big: base .* locked: .* preparing, .* syncing"
rm "$BW/probe"
unmount_fs
check "and summed up at unmount" logged "workspace big: [0-9]* requests waited over 1 s for the workspace"

echo "== a busy workspace takes no request thread"
# One request thread: requests to a busy workspace park, answered later from a
# thread of its own; none waits on the request thread.
GITFOLD_TEST_MOVE_DELAY_MS=6000 mount_fs --threads 1
ls "$W" >/dev/null                         # the other workspace, open
exec 3>"$BW/probe-sync"                    # a new file of big's, open before the move
echo synced >&3                            # (untracked: the commit leaves it upper)
echo v >>"$BW/bulk/f2"; BG commit -qam busy 3>&-   # nothing it leaves keeps fd 3
sleep 2                                    # the move holds big's lock
pids= started=$(date +%s%N)
for i in $(seq 20 29); do                  # lookups there of names never seen:
    (stat "$BW/bulk2/none$i" >/dev/null 2>&1; echo $? >"$T/parked$i") &   # uncached
    pids="$pids $!"
done
for i in $(seq 30 34); do                  # reads of files not read since mounting,
    cat "$BW/bulk2/f$i" >"$T/read$i" 2>&1 &
    pids="$pids $!"
done
for i in $(seq 35 39); do                  # and writes
    echo more >>"$BW/bulk2/f$i" &
    pids="$pids $!"
done
# And an fsync: parked as they are, holding neither a request nor a sync thread.
(perl -MIO::Handle -e 'open(my $f, ">&=", 3) or die; $f->sync or die'; echo $? >"$T/synced") &
pids="$pids $!"
sleep 0.5
t0=$(date +%s%N); echo x >"$W/probe-busy"; t1=$(date +%s%N)   # a create: reaches gitfold
took=$(((t1 - t0) / 1000000))
check "the other workspace answers meanwhile ($took ms)" test "$took" -lt 1000
t0=$(date +%s%N)
check "big's .git file too: it needs no lock" grep -q gitdir "$BW/.git"
took=$((($(date +%s%N) - t0) / 1000000))
check "at once ($took ms)" test "$took" -lt 1000
wait $pids
exec 3>&-
eq "the fsync too, once it was free" 0 "$(cat "$T/synced")"
waited=$((($(date +%s%N) - started) / 1000000))
check "the lookups waited for big ($waited ms)" test "$waited" -ge 2000
eq "and were answered (no such file) once it was free" "1 1 1 1 1 1 1 1 1 1" \
    "$(cat "$T"/parked2? | tr '\n' ' ' | sed 's/ $//')"
eq "the reads too" "30 31 32 33 34" "$(cat "$T"/read3? | tr '\n' ' ' | sed 's/ $//')"
eq "and the writes" "35 more|36 more|37 more|38 more|39 more" \
    "$(for i in $(seq 35 39); do cat "$BW/bulk2/f$i" | paste -sd' '; done | paste -sd'|')"
BG checkout -q -- bulk2
rm "$W/probe-busy" "$BW/probe-sync"
for _ in $(seq 100); do big_base && break; sleep 0.1; done
check "base follows" big_base
unmount_fs
finish
