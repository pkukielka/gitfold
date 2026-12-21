#!/usr/bin/env bash
# End-to-end test of the mount: mount and unmount (background, odd paths, a
# stopped or failing daemon, -C), version, names that appear later, many packs,
# prewarm, the untracked cache filled after it.
# usage: tests/mount.sh (or with the others: tests/run.sh); sections as in
# tests/lib.sh, each on a fresh repository (tests/fixture.sh).
set -uo pipefail

BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
NAME=mount
. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/fixture.sh"

background_mount_and_unmount() {
check "branch bg" "$BIN" -C "$REPO" branch bg
out=$("$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" 2>&1)
eq "mount returns once mounted" yes "$(mountpoint -q "$MNT" && echo yes)"
eq "and says how to unmount" yes "$(grep -q "gitfold unmount $MNT" <<<"$out" && echo yes)"
check "usable at once" test -f "$MNT/bg/a.txt"
echo bg >>"$MNT/bg/a.txt"; G "$MNT/bg" commit -qam bg      # then unmount at once
check "unmount" "$BIN" unmount "$MNT"
check "unmounted" sh -c "! mountpoint -q '$MNT'"
check "remove right after commit + unmount" "$BIN" -C "$REPO" remove bg
check "branch bg3" "$BIN" -C "$REPO" branch bg3
cd "$MNT"   # the directory under the mount: not a user of it
"$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" >/dev/null 2>&1
( cd "$MNT/bg3" && exec sleep 5 ) & HOLDER=$!   # like the `git maintenance` a commit starts
for _ in $(seq 100); do [ "$(cat /proc/$HOLDER/comm 2>/dev/null)" = sleep ] && break; sleep 0.02; done
out=$("$BIN" unmount "$MNT" 2>&1)
cd /
eq "unmount names a process using the mount" yes "$(grep -q "sleep 5" <<<"$out" && echo yes)"
eq "and waits until gitfold exits" "unmounted $MNT" "$(tail -1 <<<"$out")"
check "remove right after a busy unmount" "$BIN" -C "$REPO" remove bg3
wait
check "branch bg4" "$BIN" -C "$REPO" branch bg4
"$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" >/dev/null 2>&1
cp "$REAL_BIN" "$MNT/bg4/gitfold-copy"
out=$(timeout 20 "$MNT/bg4/gitfold-copy" unmount "$MNT" 2>&1); rc=$?
eq "unmount run from inside the mount doesn't wait for itself: only detached (exit 5)" "5 yes" "$rc $(grep -q 'in use by this command.*detached it, but gitfold keeps running' <<<"$out" && echo yes)"
for _ in $(seq 100); do flock -n "$COMMON" true 2>/dev/null && break; sleep 0.1; done
check "and gitfold exits after it" flock -n "$COMMON" true
check "remove bg4" "$BIN" -C "$REPO" remove bg4 --force
check "branch bg2" "$BIN" -C "$REPO" branch bg2
"$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" >/dev/null 2>&1
( cd "$MNT/bg2"; "$BIN" unmount "$MNT" >"$T/busy.out" 2>&1; sleep 0.5 )
eq "unmount with a shell inside detaches" yes "$(grep -q 'detached it' "$T/busy.out" && echo yes)"
for _ in $(seq 100); do flock -n "$COMMON" true 2>/dev/null && break; sleep 0.1; done
check "the daemon exits once the shell leaves" flock -n "$COMMON" true
check "a failed background mount reports the error" sh -c "! '$BIN' mount '$T/nonexistent' '$MNT' 2>&1 | grep -q mounted"
rm -f "$COMMON/gitfold/.control"; mkdir "$COMMON/gitfold/.control"   # a stale socket is replaced, a directory not
out=$("$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" 2>&1); rc=$?
rmdir "$COMMON/gitfold/.control"
eq "no control socket: not mounted, said (exit 1)" "1 no yes" "$rc $(mountpoint -q "$MNT" && echo yes || echo no) $(grep -q 'control socket' <<<"$out" && echo yes)"
: >"$COMMON/config.lock"
out=$("$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" 2>&1); rc=$?
rm "$COMMON/config.lock"
eq "the mount point not recorded: mounted all the same, said (exit 1)" "1 yes yes" "$rc $(mountpoint -q "$MNT" && echo yes) $(grep -q 'the mount is up, but recording' <<<"$out" && echo yes)"
"$BIN" unmount "$MNT" >/dev/null
mount_fs; FG=$PID
kill -HUP $FG; wait $FG
check "SIGHUP unmounts a foreground daemon cleanly" sh -c "! mountpoint -q '$MNT'"
check "remove bg2" "$BIN" -C "$REPO" remove bg2 --force
}

unmount_paths_odd_repository_names_the_d() {
"$BIN" mount --log "$T/bg.log" "$REPO" "$MNT" >/dev/null 2>&1
eq "the daemon doesn't keep the caller's directory" "/" \
    "$(for p in $(pgrep -x gitfold); do grep -qa "$T/" /proc/$p/cmdline 2>/dev/null && readlink /proc/$p/cwd; done | sort -u)"
check "unmount with a trailing slash" "$BIN" unmount "$MNT/"
ln -s "$MNT" "$T/mntlink"
"$BIN" mount --log "$T/bg.log" "$REPO" "$T/mntlink" >/dev/null 2>&1
check "mounted through a symlink" mountpoint -q "$MNT"
check "unmount through the symlink" "$BIN" unmount "$T/mntlink"
git clone -q "$REPO" "$T/r,c"; git -C "$T/r,c" branch c1
"$BIN" mount --log "$T/bg.log" "$T/r,c" "$MNT" >/dev/null 2>&1
echo c >>"$MNT/c1/a.txt"; G "$MNT/c1" commit -qam c
check "unmount of a repository with a comma in its path" "$BIN" unmount "$MNT"
check "remove right after it" "$BIN" -C "$T/r,c" remove c1
( cd "$T" && "$BIN" mount --log "$T/bg.log" repo mnt >/dev/null 2>&1 )
check "a relative repository path works" test -f "$MNT/@HEAD/a.txt"
check "unmount" "$BIN" unmount "$MNT"
check "arguments after -- work" "$BIN" mount --log "$T/bg.log" -- "$REPO" "$MNT"
check "unmount" "$BIN" unmount "$MNT"
}

names_that_appear_later_and_negative_ent() {
mount_fs
R branch ns/a
ls "$MNT" >/dev/null; ls "$MNT/ns" >/dev/null
check "missing branch absent" test ! -e "$MNT/later"
check "missing rev absent" test ! -e "$MNT/@later-tag"
check "missing namespaced branch absent" test ! -e "$MNT/ns/b"
R branch later; R tag later-tag; R branch ns/b
check "branch created afterwards opens" test -f "$MNT/later/a.txt"
check "tag created afterwards opens" test -f "$MNT/@later-tag/a.txt"
check "root listing shows them" sh -c "ls '$MNT' | grep -qx later && ls '$MNT' | grep -qx @later-tag"
check "namespace listing shows a new branch" sh -c "test -d '$MNT/ns/b' && ls '$MNT/ns' | grep -qx b"
check "dot names stay absent in the root" test ! -e "$MNT/.git"
check "missing file in a workspace" test ! -e "$MNT/later/new.txt"
echo n >"$MNT/later/new.txt"
check "created after its negative lookup" test -f "$MNT/later/new.txt"
check "missing file in a snapshot stays missing" test ! -e "$MNT/@later-tag/.ignore"
unmount_fs
check "remove later" "$BIN" -C "$REPO" remove later --force
check "remove ns/b" "$BIN" -C "$REPO" remove ns/b --force
}

many_packs_added_while_mounted() {
# The object database's pack index table was sized at open and never grew.
mount_fs
test -f "$MNT/@main/a.txt"
prev=$(R rev-parse main)
for i in $(seq 100); do
    blob=$(echo "$i" | R hash-object -w --stdin)
    tree=$(printf '100644 blob %s\tn.txt\n' "$blob" | R mktree)
    prev=$(R commit-tree "$tree" -p "$prev" -m "pack $i")
    printf '%s\n' "$prev" "$tree" "$blob" | R pack-objects -q "$COMMON/objects/pack/pack" >/dev/null
    R prune-packed
done
R branch packs "$prev"
eq "a commit in the 100th new pack opens" 100 "$(cat "$MNT/@packs/n.txt" 2>&1)"
unmount_fs
}

prewarm_walks_at_once_per_workspace_opt() {
PW=$T/pwrepo
git init -q "$PW"; mkdir "$PW/d"
for i in $(seq 5000); do echo $i >"$PW/d/f$i"; done
G "$PW" add -A; G "$PW" commit -qm many
for b in pw1 pw2 pw3; do G "$PW" branch $b; done
check "branch --prewarm none" "$BIN" -C "$PW" branch pw4 --prewarm none
eq "kept in the branch's git config" none "$(G "$PW" config --get branch.pw4.gitfoldPrewarm)"
"$BIN" mount --prewarm-walks 1 --log "$T/pw.log" "$PW" "$MNT" >/dev/null 2>&1
for b in pw1 pw2 pw3 pw4; do cat "$MNT/$b/d/f1" >/dev/null & done; wait
for _ in $(seq 200); do [ "$(grep -c 'prewarm done' "$T/pw.log")" -ge 3 ] && break; sleep 0.05; done
sleep 0.3
# Starts and ends alternate: never two walks at once.
eq "one walk at a time" "SDSDSD" "$(grep -oE 'prewarm (of [^:]*: started|done for)' "$T/pw.log" | sed 's/.*started/S/; s/.*done for/D/' | tr -d '\n')"
eq "each workspace walked once" "pw1 pw2 pw3" "$(grep -o 'prewarm done for [^:]*' "$T/pw.log" | sed 's|.*/||' | sort | xargs)"
check "a workspace that opted out isn't walked" sh -c "! grep -q 'mnt/pw4' '$T/pw.log'"
check "unmount" "$BIN" unmount "$MNT"
# Slow walks, one at a time: an unmount must not start the queued ones.
"$BIN" mount --prewarm-walks 1 --prewarm content --prewarm-threads 1 --log "$T/pw2.log" "$PW" "$MNT" >/dev/null 2>&1
for b in pw1 pw2 pw3; do cat "$MNT/$b/d/f1" >/dev/null & done; wait
started=$(grep -c ': started' "$T/pw2.log")
eq "unmount with walks queued unmounts (doesn't detach)" "unmounted $MNT" "$("$BIN" unmount "$MNT" 2>&1 | tail -1)"
eq "no walk started once it began" "$started" "$(grep -c ': started' "$T/pw2.log")"
check "--prewarm-walks 0 refused" fails "$BIN" mount --foreground --prewarm-walks 0 "$PW" "$MNT"
# A walker killed from outside (an older `gitfold unmount`, a user) drops the
# queue, but later opens are still walked.
"$BIN" mount --prewarm content --prewarm-threads 1 --prewarm-walks 1 --log "$T/pw3.log" "$PW" "$MNT" >/dev/null 2>&1
cat "$MNT/pw1/d/f1" "$MNT/pw2/d/f1" >/dev/null
WALKER=
for _ in $(seq 100); do
    WALKER=$(ps -eo pid=,args= | awk -v r="$MNT/pw1" '$2 == "gitfold" && $3 == "prewarm-walk" && $4 == r { print $1 }')
    [ -n "$WALKER" ] && break; sleep 0.02
done
check "pw1's walker found" test -n "$WALKER"
kill -TERM $WALKER 2>/dev/null
for _ in $(seq 100); do grep -q "stopped from outside" "$T/pw3.log" && break; sleep 0.05; done
check "its death taken for an outside stop" grep -q "stopped from outside" "$T/pw3.log"
cat "$MNT/pw3/d/f1" >/dev/null
for _ in $(seq 200); do grep -q "prewarm done for $MNT/pw3" "$T/pw3.log" && break; sleep 0.05; done
check "the queued walk dropped" sh -c "! grep -q 'prewarm of $MNT/pw2: started' '$T/pw3.log'"
check "later opens still walked" grep -q "prewarm done for $MNT/pw3" "$T/pw3.log"
check "unmount" "$BIN" unmount "$MNT"
G "$PW" config branch.pw1.gitfoldPrewarm content
"$BIN" mount --prewarm none --log "$T/pw4.log" "$PW" "$MNT" >/dev/null 2>&1
cat "$MNT/pw1/d/f1" >/dev/null; sleep 0.5
check "--prewarm none for the mount wins over a branch's mode" sh -c "! grep -q 'prewarm of' '$T/pw4.log'"
check "unmount" "$BIN" unmount "$MNT"
}

gitfold_prewarm_a_mode_applied_to_an_ope() {
"$BIN" mount --log "$T/pw5.log" "$PW" "$MNT" >/dev/null 2>&1
cat "$MNT/pw4/d/f1" >/dev/null; sleep 0.5
check "pw4 (none) opened unwalked" sh -c "! grep -q 'prewarm of $MNT/pw4' '$T/pw5.log'"
eq "prewarm meta: walks it at once" "walking $MNT/pw4 (meta)" "$("$BIN" -C "$PW" prewarm pw4 meta 2>&1)"
for _ in $(seq 200); do grep -q "prewarm done for $MNT/pw4" "$T/pw5.log" && break; sleep 0.05; done
check "walked" grep -q "prewarm done for $MNT/pw4" "$T/pw5.log"
eq "and kept in git config" meta "$(G "$PW" config --get branch.pw4.gitfoldPrewarm)"
eq "a workspace not open: walked when it opens" "pw3 isn't open: walked when it opens" "$("$BIN" -C "$PW" prewarm pw3 meta 2>&1)"
check "an unknown branch refused" fails "$BIN" -C "$PW" prewarm nope meta
check "unmount" "$BIN" unmount "$MNT"
eq "unmounted: only set" "set; pw4 isn't walked" "$("$BIN" -C "$PW" prewarm pw4 none 2>&1)"
eq "set" none "$(G "$PW" config --get branch.pw4.gitfoldPrewarm)"
}

an_interrupted_unmount_prewarm_resumes_s() {
mkdir -p "$T/fakebin"; printf '#!/bin/sh\nexec sleep 30\n' >"$T/fakebin/fusermount3"; chmod +x "$T/fakebin/fusermount3"
GITFOLD_PREWARM_RESUME_SECS=2 "$BIN" mount --prewarm content --prewarm-threads 1 --prewarm-walks 1 \
    --log "$T/pw6.log" "$PW" "$MNT" >/dev/null 2>&1
cat "$MNT/pw1/d/f1" "$MNT/pw2/d/f1" >/dev/null
for _ in $(seq 100); do grep -q "prewarm of $MNT/pw1: started" "$T/pw6.log" && break; sleep 0.02; done
setsid env PATH="$T/fakebin:$PATH" "$BIN" unmount "$MNT" >/dev/null 2>&1 & UM=$!
for _ in $(seq 100); do grep -q "prewarm stopped for the unmount" "$T/pw6.log" && break; sleep 0.05; done
check "pw1's walk was running when it stopped" sh -c "! grep -q 'prewarm done for $MNT/pw1' '$T/pw6.log'"
kill -KILL -- -$UM; wait $UM 2>/dev/null
check "the unmount killed before unmounting" mountpoint -q "$MNT"
for _ in $(seq 200); do grep -q "prewarm done for $MNT/pw2" "$T/pw6.log" && break; sleep 0.05; done
check "prewarm resumed by itself" grep -q "prewarm resumed: still mounted 2 s after an unmount stopped it" "$T/pw6.log"
check "the stopped walk restarted" grep -q "prewarm done for $MNT/pw1" "$T/pw6.log"
check "the queued one too" grep -q "prewarm done for $MNT/pw2" "$T/pw6.log"
check "unmount" "$BIN" unmount "$MNT"
for b in pw1 pw2 pw3 pw4; do "$BIN" -C "$PW" remove "$b" >/dev/null; done
G "$PW" branch -q -D pw4
check "the opt-out goes with the branch" fails G "$PW" config --get branch.pw4.gitfoldPrewarm
}

# One section, sharing a mount: a 5000-file repository walked, given modes,
# then unmounted half-way.
prewarm_story() { prewarm_walks_at_once_per_workspace_opt; gitfold_prewarm_a_mode_applied_to_an_ope; an_interrupted_unmount_prewarm_resumes_s; }

the_untracked_cache_filled_after_the_walk() {
# Claude Code's scan (`--no-optional-locks status`) uses an untracked cache in
# the index but never writes one: the walk's end fills it.
mkdir -p "$REPO/d/e"; echo x >"$REPO/d/e/f.txt"
R add -A; R commit -qm dirs
check "branch uc" "$BIN" -C "$REPO" branch uc
mount_fs
stat "$MNT/@main" "$MNT/uc" >/dev/null
for _ in $(seq 200); do [ "$(grep -cE "untracked cache of $MNT/(@main|uc): filled" "$LOG")" -ge 2 ] && break; sleep 0.05; done
SNAP_ADMIN=$(G "$MNT/@main" rev-parse --absolute-git-dir)
WS_ADMIN=$(G "$MNT/uc" rev-parse --absolute-git-dir)
check "filled for the snapshot" grep -q "untracked cache of $MNT/@main: filled" "$LOG"
check "and the workspace" grep -q "untracked cache of $MNT/uc: filled" "$LOG"
check "the snapshot's index has one" grep -qa UNTR "$SNAP_ADMIN/index"
check "the workspace's too" grep -qa UNTR "$WS_ADMIN/index"
eq "no copy or lock left" "" "$(ls "$SNAP_ADMIN" "$WS_ADMIN" | grep -E 'gitfold-untracked|\.lock')"
scan() { G "$1" -c core.fsmonitor= --no-optional-locks status --porcelain --untracked-files=normal; }
echo n >"$MNT/uc/d/e/new.txt"; mkdir "$MNT/uc/d/n"; echo n >"$MNT/uc/d/n/g.txt"
eq "a scan served from it sees new files" "?? d/e/new.txt
?? d/n/" "$(scan "$MNT/uc")"
rm -r "$MNT/uc/d/e/new.txt" "$MNT/uc/d/n"
eq "and their removal" "" "$(scan "$MNT/uc")"
eq "a snapshot's scan is clean" "" "$(scan "$MNT/@main")"
# A second name of the commit has its own registration, so its own index:
# each filled for its own path, neither warning.
R tag same main
stat "$MNT/@same" >/dev/null
for _ in $(seq 200); do grep -q "untracked cache of $MNT/@same: filled" "$LOG" && break; sleep 0.05; done
SAME_ADMIN=$(G "$MNT/@same" rev-parse --absolute-git-dir)
check "two names of a commit: two registrations" test "$SAME_ADMIN" != "$SNAP_ADMIN"
check "each filled" sh -c "grep -qa UNTR '$SNAP_ADMIN/index' && grep -qa UNTR '$SAME_ADMIN/index'"
eq "no warning in either" "" "$(scan "$MNT/@main" 2>&1; scan "$MNT/@same" 2>&1)"
# core.untrackedCache=false: git would drop one, none is filled.
R config core.untrackedCache false
R tag off main
stat "$MNT/@off" >/dev/null
for _ in $(seq 200); do grep -q "prewarm done for $MNT/@off" "$LOG" && break; sleep 0.05; done
sleep 0.5
check "none with core.untrackedCache=false" fails grep -qa UNTR "$(G "$MNT/@off" rev-parse --absolute-git-dir)/index"
check "nor said" fails grep -q "untracked cache of $MNT/@off" "$LOG"
R config --unset core.untrackedCache
unmount_fs
# Mounted elsewhere: git stamps the cache with the work tree's path, and would
# warn on every scan; it is dropped (and the walk, off here, fills it again).
MNT=$T/mnt2; mkdir -p "$MNT"
mount_fs --prewarm none
eq "mounted elsewhere: no warning" "" "$(scan "$MNT/uc" 2>&1)"
check "the old path's cache dropped" fails grep -qa UNTR "$WS_ADMIN/index"
unmount_fs
check "remove uc" "$BIN" -C "$REPO" remove uc --force
}

unmount_of_a_stopped_daemon() {
mount_fs
kill -STOP $PID
timeout 10 "$BIN" unmount "$MNT" >/dev/null 2>&1
check "unmounts without the daemon's answer" sh -c "! mountpoint -q '$MNT'"
kill -CONT $PID; wait $PID 2>/dev/null
}

version() {
eq "--version names the build" yes "$("$BIN" --version | grep -qE '^gitfold [0-9]+\.[0-9]+\.[0-9]+' && echo yes)"
mount_fs
out=$("$BIN" version "$MNT" 2>&1)
eq "the daemon runs the same build" "$(sed -n "s/^gitfold //p" <<<"$out")" "$(sed -n "s/^daemon //p" <<<"$out")"
check "version of a mount exits 0" "$BIN" version "$MNT"
check "version of a non-mount fails" fails "$BIN" version "$T"
check "the daemon logged its version" grep -q "gitfold .*: mounting" "$LOG"
kill -STOP $PID
rc=$("$BIN" version "$MNT" >/dev/null 2>&1; echo $?)
kill -CONT $PID
eq "a daemon that doesn't answer: exit code 5 (not a mismatch)" 5 "$rc"
unmount_fs
}

an_unmount_that_fails_lets_prewarm_resum() {
R branch rs1; R branch rs2
mkdir -p "$T/fakebin"
printf '#!/bin/sh\necho "fusermount3: simulated failure" >&2\nexit 1\n' >"$T/fakebin/fusermount3"
chmod +x "$T/fakebin/fusermount3"
"$BIN" mount --log "$T/resume.log" "$REPO" "$MNT" >/dev/null 2>&1
cat "$MNT/rs1/a.txt" >/dev/null
check "the unmount fails" fails env PATH="$T/fakebin:$PATH" "$BIN" unmount "$MNT"
check "and the mount stays" mountpoint -q "$MNT"
cat "$MNT/rs2/a.txt" >/dev/null
for _ in $(seq 100); do grep -q "prewarm done for $MNT/rs2" "$T/resume.log" && break; sleep 0.05; done
check "prewarm resumed" grep -q "prewarm resumed" "$T/resume.log"
check "a workspace opened afterwards is walked" grep -q "prewarm done for $MNT/rs2" "$T/resume.log"
check "unmount" "$BIN" unmount "$MNT"
}

# The FUSE connection of the mount at $MNT, and waiting until it has $1
# requests in flight; aborting it (what the guide tells users to do).
connection() { mountpoint -d "$MNT" | cut -d : -f 2; }
in_flight() {
    for _ in $(seq 100); do
        [ "$(cat "/sys/fs/fuse/connections/$conn/waiting")" -ge "$1" ] && return
        sleep 0.05
    done
    return 1
}
# Only while a thread of the daemon is left (its main thread may have exited):
# in these tests a request stuck in the mount is why, and keeps the mount, so
# the number is still this connection's. Once the daemon is gone, the kernel
# may give the number to another suite's new mount, which this would abort.
abort_connection() {
    grep -L '^State:.*Z' /proc/"$PID"/task/*/status 2>/dev/null | grep -q . || return 0
    { echo 1 >"/sys/fs/fuse/connections/$conn/abort"; } 2>/dev/null
}
# Without fusectl a stuck daemon can be neither freed nor killed: such a
# test would hang the run, so it is skipped.
fusectl() { mountpoint -q /sys/fs/fuse/connections || { echo "skip: fusectl isn't mounted"; false; }; }

a_daemon_stuck_on_its_own_mount_still_ex() {
fusectl || return 0
GITFOLD_TEST_HANG=.hang GITFOLD_TEST_HANG_SELF=1 mount_fs
conn=$(connection)
check "the daemon's own request is in flight, never answered" in_flight 1
kill -TERM $PID
for _ in $(seq 100); do grep -q "detached it" "$LOG" && break; sleep 0.05; done
check "busy with it: the first signal detaches the mount" grep -q "detached it" "$LOG"
kill -TERM $PID
for _ in $(seq 100); do flock -n "$REPO/.git" true && break; sleep 0.05; done
check "the second ends the daemon: the repository lock is free" flock -n "$REPO/.git" true
# Had it stayed stuck: freed as the guide says, for what follows.
abort_connection
wait $PID 2>/dev/null; rc=$?
eq "exiting with the second signal's code, not success" 143 "$rc"
mount_fs
check "and it mounts again" mountpoint -q "$MNT"
unmount_fs
}

the_daemon_doesn_t_wait_on_its_own_mount() {
fusectl || return 0
R branch hw
GITFOLD_TEST_HANG=.hang mount_fs --threads 1 --prewarm none
conn=$(connection)
# Opening it changes the root's names: its attributes are asked for again.
ls "$MNT/hw" >/dev/null
stat "$MNT/.hang" >/dev/null 2>&1 &
hang=$!
check "the only request thread is taken" in_flight 1
timeout 20 "$BIN" unmount "$MNT" >/dev/null 2>&1 &
un=$!
for _ in $(seq 100); do grep -q "prewarm stopped for the unmount" "$LOG" && break; sleep 0.05; done
check "stopping prewarm for an unmount doesn't wait on the mount" \
    grep -q "prewarm stopped for the unmount" "$LOG"
abort_connection
# Its request thread stays in the hook, so it never ends by itself; with
# the connection aborted nothing in it waits on the mount: killed.
kill -KILL $PID
wait $un $hang $PID 2>/dev/null
}

c_for_mount_relative_paths_from_there() {
(cd "$T" && "$BIN" -C repo mount . ../mnt >/dev/null 2>&1)
check "mounted in the background through -C" mountpoint -q "$MNT"
check "and serves the repository" test -d "$MNT/@HEAD"
check "unmount" "$BIN" unmount "$MNT"
}

the_commit_graph_kept_current() {
graphs=$COMMON/objects/info/commit-graphs
written() { grep -c "commit-graph: written" "$LOG"; }
until_written() { # n: until the log says it was written n times
    for _ in $(seq 200); do [ "$(written)" -ge "$1" ] && return; sleep 0.05; done
}
check "no commit-graph to begin with" fails test -e "$COMMON/objects/info/commit-graph" -o -e "$graphs"
GITFOLD_COMMIT_GRAPH_SECS=1 mount_fs
cat "$MNT/@HEAD/a.txt" >/dev/null
sleep 2.5
check "not for fewer missing commits than git's maintenance waits for (100)" fails test -e "$graphs"
unmount_fs
R config maintenance.commit-graph.auto 1
GITFOLD_COMMIT_GRAPH_SECS=1 mount_fs
until_written 1
check "written at mount once enough are missing, split, as git maintenance writes it" test -f "$graphs/commit-graph-chain"
check "git takes it" R commit-graph verify
tip=$(R commit-tree -p main -m new "main^{tree}")
R update-ref refs/heads/moved "$tip"
until_written 2
eq "written again once a branch moved" 2 "$(written)"
sleep 2.5
eq "not again while nothing moved" 2 "$(written)"
unmount_fs
for off in core.commitGraph=false maintenance.commit-graph.auto=0 maintenance.auto=false; do
    rm -rf "$graphs"
    R config "${off%%=*}" "${off#*=}"
    : >"$LOG"
    GITFOLD_COMMIT_GRAPH_SECS=1 mount_fs
    cat "$MNT/@HEAD/a.txt" >/dev/null
    sleep 2.5
    check "none with $off" fails test -e "$graphs"
    eq "nor said" 0 "$(written)"
    unmount_fs
    R config maintenance.commit-graph.auto 1
    R config --unset core.commitGraph; R config --unset maintenance.auto
done
}

the_sizes_kept_on_disk() {
sizes=$COMMON/gitfold/.sizes
# File sizes the last workspace open asked the object database for.
asked() { grep -o '[0-9]* file sizes' "$LOG" | tail -1 | cut -d' ' -f1; }
right() { [ "$(cat "$MNT/sz/d/b.txt")" = b ] && [ "$(stat -c %s "$MNT/sz/a.txt")" = 2 ]; }
R branch sz main
mount_fs
check "a workspace opens" right
eq "its sizes asked of the object database" 3 "$(asked)"
unmount_fs
check "kept at unmount" test -s "$sizes"
: >"$LOG"; mount_fs
check "the workspace opens again, its files as they were" right
eq "none asked for" 0 "$(asked)"
echo new >"$MNT/sz/n.txt"; G "$MNT/sz" add n.txt; G "$MNT/sz" commit -qm new
unmount_fs
truncate -s -1 "$sizes"
: >"$LOG"; mount_fs
check "a damaged file: the workspace opens all the same" right
check "said" grep -q "WARN.*sizes kept in .* are damaged" "$LOG"
eq "all asked for again, the new file's too" 4 "$(asked)"
unmount_fs
: >"$LOG"; mount_fs
check "written anew" right
eq "none asked for again" 0 "$(asked)"
unmount_fs
# A replaced object's size isn't its id's.
R replace "$(R rev-parse main:a.txt)" "$(echo longer | R hash-object -w --stdin)"
: >"$LOG"; RUST_LOG=info,gitfold=debug mount_fs
check "with replace refs the workspace opens" test -f "$MNT/sz/d/b.txt"
check "the sizes kept aren't used" grep -q "sizes not kept on disk: the repository has replace refs" "$LOG"
eq "all asked for" 4 "$(asked)"
unmount_fs
}

section "background mount and unmount" background_mount_and_unmount
section "the sizes kept on disk" the_sizes_kept_on_disk
section "unmount: paths, odd repository names, the daemon's directory" unmount_paths_odd_repository_names_the_d
section "names that appear later, and negative entries" names_that_appear_later_and_negative_ent
section "many packs added while mounted" many_packs_added_while_mounted
section "prewarm: walks, per-workspace modes, an interrupted unmount" prewarm_story
section "the untracked cache filled after the walk" the_untracked_cache_filled_after_the_walk
section "unmount of a stopped daemon" unmount_of_a_stopped_daemon
section "version" version
section "an unmount that fails lets prewarm resume" an_unmount_that_fails_lets_prewarm_resum
section "a daemon stuck on its own mount still exits" a_daemon_stuck_on_its_own_mount_still_ex
section "the daemon doesn't wait on its own mount" the_daemon_doesn_t_wait_on_its_own_mount
section "-C for mount: relative paths from there" c_for_mount_relative_paths_from_there
section "the commit-graph kept current" the_commit_graph_kept_current
finish
