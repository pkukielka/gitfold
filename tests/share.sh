#!/usr/bin/env bash
# End-to-end test of shared workspace inodes (the default; `gitfold mount
# --no-share-inodes` turns them off): files unchanged from the base have one
# inode in every workspace, and a modifying request moves the path in that
# workspace to its private inode.
# usage: tests/share.sh (or with the others: tests/run.sh); sections as in
# tests/lib.sh, each on a fresh repository (tests/fixture.sh). Shared inodes
# whatever MOUNT_FLAGS says, but in the section that turns them off.
set -uo pipefail

BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
NAME=share
. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/fixture.sh"

# Mounts with shared inodes, the default (without MOUNT_FLAGS: it may turn
# them off).
share_mount() { MOUNT_FLAGS= mount_fs "$@"; }
ino() { stat -c %i "$1"; }
# Commits files f1..f8, g1..g4, h1..h2 (distinct content each), dup1 and dup2
# (the same) and an executable on main, and branches w1 and w2 from it.
files() {
    for f in f1 f2 f3 f4 f5 f6 f7 f8 g1 g2 g3 g4 h1 h2; do echo "$f" >"$REPO/$f"; done
    echo dup >"$REPO/dup1"; echo dup >"$REPO/dup2"
    printf '#!/bin/sh\n' >"$REPO/run.sh"; chmod +x "$REPO/run.sh"
    R add -A; R commit -qm files
    R branch w1; R branch w2
}
W1() { git -C "$MNT/w1" -c user.name=t -c user.email=t@t "$@"; }
W2() { git -C "$MNT/w2" "$@"; }

sharing_and_demotion() {
files
share_mount
A=$MNT/w1 B=$MNT/w2
shared=$(ino "$B/f1")
eq "same inode in both workspaces" "$shared" "$(ino "$A/f1")"
check "distinct content, distinct inodes" test "$(ino "$A/f1")" != "$(ino "$A/f2")"
check "identical files at two paths, distinct inodes" test "$(ino "$A/dup1")" != "$(ino "$A/dup2")"
check "executables not shared" test "$(ino "$A/run.sh")" != "$(ino "$B/run.sh")"
check "statfs of a shared file: the repository's file system" test "$(stat -f -c %b "$A/f1")" -gt 0
eq "plain readdir agrees with lookup" "$(ino "$A/d/b.txt")" "$(ls -i "$B/d" | awk '$2 == "b.txt" { print $1 }')"
eq "nlink 1" 1 "$(stat -c %h "$A/f1")"
eq "same attributes" "$(stat -c '%s %a %Y %Z' "$A/f1")" "$(stat -c '%s %a %Y %Z' "$B/f1")"
eq "the index records the shared inode" "$(( $(ino "$A/a.txt") & 0xffffffff ))" \
    "$(W1 ls-files --debug a.txt | awk '/ino:/ { print $4 }')"
check "git status clean" test -z "$(W1 status --porcelain)"
for f in f1 f2 f3 f4 f5 f6 f7 f8; do cat "$B/$f" >/dev/null; done   # cached in w2

echo app >>"$A/f1"
echo new >"$A/f2"
perl -e 'open(F, "+<", $ARGV[0]) or die "$!\n"; print F "RW"' "$A/f3"
perl -e 'truncate($ARGV[0], 1) or die "$!\n"' "$A/f4"
chmod 755 "$A/f5"
touch -d "2001-02-03 04:05:06" "$A/f6"
perl -e 'use Fcntl; sysopen(F, $ARGV[0], O_WRONLY | O_CREAT) or die "$!\n"' "$A/f7"
eq "append" "$(printf 'f1\napp')" "$(cat "$A/f1")"
eq "O_TRUNC" new "$(cat "$A/f2")"
eq "O_RDWR write" "$(printf 'RW\n')" "$(cat "$A/f3")"
eq "truncate(path)" f "$(cat "$A/f4")"
eq "chmod" 755 "$(stat -c %a "$A/f5")"
eq "touch" 2001 "$(date -r "$A/f6" +%Y)"
for f in f1 f2 f3 f4 f5 f6 f7; do
    check "$f: private inode in w1 after the change" test "$(ino "$A/$f")" != "$(ino "$B/$f")"
    eq "$f: w2 still reads the original" "$f" "$(cat "$B/$f")"
done
eq "w2 keeps its modes" 644 "$(stat -c %a "$B/f5")"
eq "w2 keeps its times" "$(stat -c %Y "$B/f1")" "$(stat -c %Y "$B/f6")"
eq "git status in w1" "$(printf ' M f1\n M f2\n M f3\n M f4\n M f5')" "$(W1 status --porcelain)"
check "git status in w2 clean" test -z "$(W2 status --porcelain)"
# Accepted deviation: fchmod through a read-only descriptor of a shared file.
err=$(perl -e 'open(F, "<", $ARGV[0]) or die; chmod(0600, \*F) or die "$!\n"' "$A/f8" 2>&1)
eq "fchmod on an O_RDONLY fd: ESTALE" "Stale file handle" "$err"
eq "and the file stays shared" "$(ino "$B/f8")" "$(ino "$A/f8")"
check "chown to the owner" chown "$(id -u)" "$A/f8"
eq "stays shared" "$(ino "$B/f8")" "$(ino "$A/f8")"
unmount_fs; share_mount
check "inode stable across remounts" test "$(ino "$B/f8")" = "$(ino "$A/f8")"
eq "and git status still clean in w2" "" "$(W2 status --porcelain)"
}

renames_and_removals() {
files
share_mount
A=$MNT/w1 B=$MNT/w2
cat "$A/g1" "$A/g2" "$A/g3" "$B/g1" "$B/g2" "$B/g3" >/dev/null
# An unlink or rename on a shared inode would change it in w2 too (its link
# count, its ctime): a watch there would see it.
if command -v inotifywait >/dev/null; then
    cat "$B/dup1" "$B/dup2" >/dev/null
    inotifywait -qm -e attrib,delete_self,move_self "$B/g1" "$B/g2" "$B/g3" "$B/d/b.txt" \
        "$B/dup1" "$B/dup2" >"$T/events" &
    watch=$!; sleep 0.5
else
    echo "skip: no inotifywait (in the nix shell), so no check that w2's inodes stay untouched"
fi
mv "$A/g1" "$A/g1b"
eq "renamed shared file" g1 "$(cat "$A/g1b")"
check "gone from the old name" test ! -e "$A/g1"
eq "the other workspace keeps it" g1 "$(cat "$B/g1")"
echo more >>"$A/g1b"
eq "write after rename" "$(printf 'g1\nmore')" "$(cat "$A/g1b")"
eq "the other workspace unchanged" g1 "$(cat "$B/g1")"
rm "$A/g2"
check "removed" test ! -e "$A/g2"
eq "the other workspace keeps it" g2 "$(cat "$B/g2")"
eq "with nlink 1" 1 "$(stat -c %h "$B/g2")"
mv "$A/dup1" "$A/dup2"
check "mv onto an identical file" test ! -e "$A/dup1"
eq "the other workspace keeps both" "dup dup" "$(cat "$B/dup1" "$B/dup2" | tr '\n' ' ' | sed 's/ $//')"
echo new >"$A/tmp"; mv "$A/tmp" "$A/g3"
eq "renamed onto a shared file" new "$(cat "$A/g3")"
eq "the other workspace keeps the original" g3 "$(cat "$B/g3")"
# Renaming the directory copies its files up, but the kernel keeps their
# entries, with the shared inode.
cat "$A/d/b.txt" "$B/d/b.txt" >/dev/null
mv "$A/d" "$A/d2"; rm "$A/d2/b.txt"
check "removed in a renamed directory" test ! -e "$A/d2/b.txt"
eq "the other workspace keeps it" b "$(cat "$B/d/b.txt")"
if [ -n "${watch:-}" ]; then
    sleep 0.5; kill "$watch"
    eq "w2's files untouched (inotify)" "" "$(cat "$T/events")"
fi
eq "git status in w1" "$(printf ' D d/b.txt\n D d/c.txt\n D dup1\n D g1\n D g2\n M g3\n?? d2/\n?? g1b')" \
    "$(W1 status --porcelain)"
check "git status in w2 clean" test -z "$(W2 status --porcelain)"
}

base_moves() {
files
share_mount
A=$MNT/w1 B=$MNT/w2
STATE=$REPO/.git/gitfold/w1
wait_base() {
    for _ in $(seq 100); do
        [ "$(cat "$STATE/base" 2>/dev/null)" = "$(R rev-parse w1)" ] && return 0
        sleep 0.1
    done
    return 1
}
cat "$A/h1" "$A/h2" "$B/h1" >/dev/null
before=$(stat -c '%i %s %Y' "$A/h1")
# Moved outside the workspace: h1 changes in the new tip.
R checkout -q -b tmp w1; echo changed >"$REPO/h1"; R commit -qam h1; R checkout -q main
R update-ref refs/heads/w1 tmp
check "base follows the external move" wait_base
eq "w1 still shows the old h1" h1 "$(cat "$A/h1")"
eq "with its stat" "$before" "$(stat -c '%i %s %Y' "$A/h1")"
eq "w2 unaffected" h1 "$(cat "$B/h1")"
echo x >>"$A/h1"
eq "a write after the move" "$(printf 'h1\nx')" "$(cat "$A/h1")"
eq "w2 still unaffected" h1 "$(cat "$B/h1")"
# A commit in w1: its file becomes lower again, stamped (private).
echo y >>"$A/h2"
W1 commit -qam h2
check "base follows the commit" wait_base
eq "committed file content" "$(printf 'h2\ny')" "$(cat "$A/h2")"
eq "w2's h2" h2 "$(cat "$B/h2")"
check "w1 clean after the commit (h1 committed with -a)" test -z "$(W1 status --porcelain)"
check "w2 clean" test -z "$(W2 status --porcelain)"
}

without_sharing() {
files
MOUNT_FLAGS= mount_fs --no-share-inodes
A=$MNT/w1 B=$MNT/w2
check "--no-share-inodes: an inode per workspace" test "$(ino "$A/f1")" != "$(ino "$B/f1")"
eq "  derived from the path, as the index records" "$(( $(ino "$A/f1") & 0xffffffff ))" \
    "$(W1 ls-files --debug f1 | awk '/ino:/ { print $4 }')"
check "  git status clean" test -z "$(W1 status --porcelain)"
}

section "shared inodes and demotion" sharing_and_demotion
section "without shared inodes" without_sharing
section "renames and removals of shared files" renames_and_removals
section "base moves with shared files" base_moves
finish
