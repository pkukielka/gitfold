#!/usr/bin/env bash
# End-to-end test of the management commands: branch and its forks, list,
# changes, remove (exit codes, while mounted) and prune.
# usage: tests/manage.sh (or with the others: tests/run.sh); sections as in
# tests/lib.sh, each on a fresh repository (tests/fixture.sh).
set -uo pipefail

BIN=$(realpath "$(dirname "$0")/../target/release/gitfold")
NAME=manage
. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/fixture.sh"

branch() {
check "branch from HEAD" "$BIN" -C "$REPO" branch agent/one
check "branch --from" "$BIN" -C "$REPO" branch two --from main
check "names starting with @ refused" fails "$BIN" -C "$REPO" branch @x
check "existing branch refused" fails "$BIN" -C "$REPO" branch two
}

list() {
eq "nothing yet" "no workspaces" "$("$BIN" -C "$REPO" list 2>/dev/null)"
# Named after its commit, before 0.7; and a worktree of the user's named alike.
mkdir -p "$COMMON/worktrees/gitfold-0123456789ab" "$COMMON/worktrees/gitfold-ba9876543210"
echo "managed by gitfold" >"$COMMON/worktrees/gitfold-0123456789ab/locked"
mount_fs
check "a snapshot registration named as before 0.7 removed at the mount" test ! -e "$COMMON/worktrees/gitfold-0123456789ab"
check "not one gitfold didn't make" test -d "$COMMON/worktrees/gitfold-ba9876543210"
rm -r "$COMMON/worktrees/gitfold-ba9876543210"
W1=$MNT/agent/one; W2=$MNT/two
echo changed >>"$W1/a.txt"; rm "$W1/d/b.txt"; echo new >"$W1/new.txt"
echo x >>"$W2/a.txt"; G "$W2" commit -qam x
for _ in $(seq 50); do [ "$(cat "$COMMON/gitfold/two/base")" = "$(R rev-parse two)" ] && break; sleep 0.1; done
ls "$MNT/@HEAD" >/dev/null                     # a snapshot registration
# The mounted gitfold counts in the background: not yet at the first ask.
"$BIN" -C "$REPO" list >/dev/null 2>"$T/first.err"
check "first list after mounting: counts being worked out, said" grep -q "still counting" "$T/first.err"
# Every workspace counted (no note on stderr), and counted well (numbers).
counted() {
    [ -z "$("$BIN" -C "$REPO" list 2>&1 >/dev/null)" ] &&
        "$BIN" -C "$REPO" list 2>/dev/null | awk '$1 == "agent/one" { found = 1; ok = ($2 ~ /^[0-9]+$/) } END { exit !(found && ok) }'
}
for _ in $(seq 100); do counted && break; sleep 0.1; done
check "  a moment later, there" counted
}

the_repository_from_the_current_director() {
L=$("$BIN" -C "$REPO" list 2>&1)
eq "from its work tree" "$L" "$(cd "$REPO" && "$BIN" list 2>&1)"
eq "from a subdirectory" "$L" "$(cd "$REPO/d" && "$BIN" list 2>&1)"
eq "from inside a workspace" "$L" "$(cd "$W1/d" && "$BIN" list 2>&1)"
eq "-C after the command too" "$L" "$("$BIN" list -C "$REPO" 2>&1)"
check "outside any repository, an error naming the directory" sh -c "cd / && '$BIN' list 2>&1 | grep -q 'no git repository at or above /$'"
eq "from inside .git" "$L" "$(cd "$REPO/.git" && "$BIN" list 2>&1)"
# Into a pipe nobody reads any more (`| head` done): exit 141, as a shell
# reports for git, with nothing said (it used to panic), and cleaned up after.
closed_pipe() { # command...: its exit code, then what it said on stderr
    perl -e 'pipe(R, W) or die; close R; open(STDOUT, ">&W") or die; exec @ARGV' "$@" 2>"$T/pipe.err"
    echo "$? $(cat "$T/pipe.err")"
}
eq "list into a closed pipe: ended quietly, as git" "141 " "$(closed_pipe "$BIN" -C "$REPO" list)"
eq "changes too" "141 " "$(closed_pipe "$BIN" -C "$REPO" changes agent/one)"
eq "with -z too (no newline to flush it)" "141 " "$(closed_pipe "$BIN" -C "$REPO" changes -z agent/one)"
mkdir "$T/tmp"
eq "changes -- PATH too" "141 " "$(TMPDIR=$T/tmp closed_pipe "$BIN" -C "$REPO" changes -- a.txt)"
eq "leaving no temporary index behind" "" "$(ls -A "$T/tmp")"
out=$(closed_pipe "$BIN" -C "$REPO" changes no/such)
eq "a refusal keeps its exit code" 3 "${out%% *}"
out=$(closed_pipe "$BIN" -C "$REPO" branch piped --from agent/one --from two)
eq "a branch of two, merged by git, made all the same (git's output on stderr)" \
    "141 $(R rev-parse agent/one)" "${out%% *} $(R rev-parse piped^1)"
"$BIN" -C "$REPO" remove --force piped >/dev/null; R branch -D -q piped
EXPECT=$(printf 'M\ta.txt\nD\td/b.txt\nA\tnew.txt')
eq "changes while mounted: modified, deleted, added, by path" "$EXPECT" "$("$BIN" -C "$REPO" changes agent/one 2>&1)"
eq "--stat: lines added and removed, and git's summary" "M	1	0	a.txt
D	0	1	d/b.txt
A	1	0	new.txt
 3 files changed, 2 insertions(+), 1 deletion(-)" "$("$BIN" -C "$REPO" changes --stat agent/one 2>&1)"
eq "list: when each last changed (a file written; a commit)" "yes yes" "$(awk '$1 == "agent/one" || $1 == "two" { print ($6 ~ /^[0-9]+s$/ ? "yes" : $6) }' <<<"$L" | xargs)"
eq "list mounted: the counts, from the mounted gitfold" "2 1 0|0 0 0" \
    "$(awk '$1 == "agent/one" || $1 == "two" { print $2, $3, $4 }' <<<"$L" | paste -sd'|')"
# A client that connects and sends nothing holds up no other.
perl -MIO::Socket::UNIX -e 'my $held = IO::Socket::UNIX->new(Peer => shift) or die; open(my $f, ">", shift); close $f; sleep 60' \
    "$COMMON/gitfold/.control" "$T/silent.connected" & SILENT=$!
for _ in $(seq 50); do [ -e "$T/silent.connected" ] && break; sleep 0.1; done
eq "list while another client is silent: answered" "2 1 0" "$("$BIN" -C "$REPO" list 2>/dev/null | awk '$1 == "agent/one" { print $2, $3, $4 }')"
check "  (it was still connected)" kill "$SILENT"; wait "$SILENT" 2>/dev/null
J=$("$BIN" -C "$REPO" list --json 2>/dev/null)
eq "list --json: a line a row, no header" "$(($(wc -l <<<"$L") - 1))" "$(wc -l <<<"$J")"
check "  the workspace, its path, its counts" grep -qF \
    "{\"branch\":\"agent/one\",\"workspace\":true,\"path\":\"$MNT/agent/one\",\"parent\":null,\"follows\":null,\"creator\":null,\"base\":\"$(R rev-parse agent/one)\",\"changed\":2,\"deleted\":1,\"ignored\":0," <<<"$J"
# The counts are kept, and told at once: those of a workspace changed since
# as they were, marked, while it is counted again.
of() { "$BIN" -C "$REPO" list 2>/dev/null | awk -v b="$1" '$1 == b { print $2, $3, $4 }'; }
until_counts() { for _ in $(seq 100); do [ "$(of agent/one)" = "$1" ] && return 0; sleep 0.1; done; return 1; }
sleep 0.5                                     # a pass the lists above started, done
echo more >"$W1/more.txt"; sleep 6            # no longer just counted
eq "changed since counted: the counts as they were, marked" "2~ 1~ 0~|0 0 0" "$(of agent/one)|$(of two)"
check "  then counted again" until_counts "3 1 0"
rm "$W1/more.txt"; sleep 6
check "  --json: stale" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -F '\"changed\":3,' | grep -qF '\"stale\":true'"
check "  then counted again" until_counts "2 1 0"
check "  --json: not stale" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -qF '\"stale\":false'"
eq "list --stat: the lines in total" "+2 -1" "$("$BIN" -C "$REPO" list --stat 2>&1 | awk '$1 == "agent/one" { print $5, $6 }')"
eq "changes -z: NUL-terminated" "M	a.txt|D	d/b.txt|A	new.txt|" "$("$BIN" -C "$REPO" changes -z agent/one | tr '\0' '|')"
eq "a committed workspace has none" "" "$("$BIN" -C "$REPO" changes two 2>&1)"
check "an unknown workspace refused" fails "$BIN" -C "$REPO" changes nope
eq "in a workspace, it's that one's" "$EXPECT" "$(cd "$W1" && "$BIN" changes 2>&1)"
eq "from a subdirectory of it too" "$EXPECT" "$(cd "$W1/d" && "$BIN" changes 2>&1)"
check "outside a workspace, the branch must be named" sh -c "cd '$REPO' && '$BIN' changes 2>&1 | grep -q 'not in a gitfold workspace'"
mkdir -p "$T/mnt2"
check "second mount of the repository refused" fails timeout 5 "$BIN" mount "$REPO" "$T/mnt2"
check "second mount point not mounted" fails mountpoint -q "$T/mnt2"
out=$("$BIN" -C "$REPO" remove agent/one 2>&1)
eq "remove of a workspace with changes refused while mounted" yes "$(grep -q uncommitted <<<"$out" && echo yes)"
check "prune refused while mounted" fails "$BIN" -C "$REPO" prune
check "the git common directory is what is locked" fails flock -n "$COMMON" true
check "counted again after the removal refused (its counts forgotten)" until_counts "2 1 0"
unmount_fs
KEPT=$COMMON/gitfold/.counts
row() { awk -v b="$1" '$1 == b { print $2, $3, $4, ($6 ~ /^[0-9]+[smhd]$/ ? "yes" : $6) }'; }
out=$("$BIN" -C "$REPO" list 2>"$T/list.err")
eq "unmounted: the counts the mounted gitfold left, the rest shown" "2 1 0 yes|0 0 0 yes" \
    "$(row agent/one <<<"$out")|$(row two <<<"$out")"
eq "  nothing to say about them" "" "$(cat "$T/list.err")"
check "  --json: the same, not stale, no path" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -F '\"stale\":false' | grep -qF '\"path\":null,\"parent\":null,\"follows\":null,\"creator\":null,\"base\":\"$(R rev-parse agent/one)\",\"changed\":2,\"deleted\":1,\"ignored\":0,'"
# A base moved while unmounted: what was counted isn't the workspace any more.
cp "$COMMON/gitfold/two/base" "$T/two.base"; R rev-parse main >"$COMMON/gitfold/two/base"
eq "  a base moved since: its counts marked, the others not" "0~ 0~ 0~|2 1 0" "$(of two)|$(of agent/one)"
cp "$T/two.base" "$COMMON/gitfold/two/base"
cp "$KEPT" "$T/kept"
"$BIN" -C "$REPO" remove --check agent/one >/dev/null 2>&1; "$BIN" -C "$REPO" remove agent/one >/dev/null 2>&1
"$BIN" -C "$REPO" branch two --with-changes --from agent/one >/dev/null 2>&1
eq "  a removal refused changes nothing, nor a fork: counts kept" "2 1 0|0 0 0" "$(of agent/one)|$(of two)"
# A workspace made or removed with nothing mounted isn't the one counted.
fake() { printf 'tmpw\t0\t0\t9\t9\t9\t-\t\t0\t%s\n' "$(cat "$COMMON/gitfold/two/base")" >>"$KEPT"; }
fake; "$BIN" -C "$REPO" branch tmpw --with-changes --from two >/dev/null 2>&1
eq "  a workspace made unmounted: no counts of one before it" "- - -|2 1 0" "$(of tmpw)|$(of agent/one)"
fake; eq "    (as they would show)" "9 9 9" "$(of tmpw)"
check "  one removed unmounted" sh -c "'$BIN' -C '$REPO' remove tmpw >/dev/null 2>&1 && test ! -e '$COMMON/gitfold/tmpw'"
R branch -qD tmpw
eq "    its counts dropped, the others kept" "0|2 1 0" "$(grep -c '^tmpw	' "$KEPT")|$(of agent/one)"
rm "$KEPT"
out=$("$BIN" -C "$REPO" list 2>"$T/list.err")
eq "none left: no counts (each base's tree would be loaded), the rest shown" "- - - yes" "$(row agent/one <<<"$out")"
check "  saying how to have them" grep -q -- "list --stat" "$T/list.err"
check "  --json: counts null" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -qF '\"changed\":null,\"deleted\":null,\"ignored\":null,'"
out=$("$BIN" -C "$REPO" list --stat 2>/dev/null)
eq "--stat: worked out here, workspace with changes" "2 1 0 +2 -1" "$(echo "$out" | awk '$1 == "agent/one" { print $2, $3, $4, $5, $6 }')"
out=$("$BIN" -C "$REPO" list --counts 2>/dev/null)
eq "--counts: still taken, the same without the lines" "2 1" "$(echo "$out" | awk '$1 == "agent/one" { print $2, $3 }')"
eq "  committed workspace is clean" "0 0" "$(echo "$out" | awk '$1 == "two" { print $2, $3 }')"
eq "  no longer in the help" "" "$("$BIN" list --help 2>&1 | grep -e '--counts ')"
# A gitfold that died left its counts as they were when it last counted.
cp "$T/kept" "$KEPT"
mount_fs
check "mounted: what the last one left is gone" test ! -e "$KEPT"
ls "$MNT/agent/one" >/dev/null                # open: shown
check "  counted" until_counts "2 1 0"
check "  and kept" sh -c "for _ in \$(seq 50); do test -e '$KEPT' && exit 0; sleep 0.1; done; exit 1"
echo more >"$MNT/agent/one/more.txt"
kill -9 $PID; wait $PID 2>/dev/null
"$BIN" unmount "$MNT" >/dev/null 2>&1
eq "after a crash: the counts it last kept, all marked" "2~ 1~ 0~|0~ 0~ 0~" "$(of agent/one)|$(of two)"
check "  --json: stale" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -F '\"changed\":2,' | grep -qF '\"stale\":true'"
mount_fs; rm "$MNT/agent/one/more.txt"; unmount_fs
eq "unmounted before anything was counted: none" "- - -" "$(of agent/one)"
eq "changes unmounted: the same" "$EXPECT" "$("$BIN" -C "$REPO" changes agent/one 2>&1)"
check "  --json: none open" sh -c "'$BIN' -C '$REPO' list --json 2>/dev/null | grep -F '\"branch\":\"agent/one\"' | grep -qF '\"open\":false'"
eq "  not marked for it: nothing is mounted" "" "$("$BIN" -C "$REPO" list 2>/dev/null | grep 'not open')"
# Mounted: only the open ones by default; all with -a, and in --json.
mount_fs
ls "$MNT/agent/one" >/dev/null
shown() { out=$("$BIN" -C "$REPO" list 2>"$T/shut.err"); grep -q "not open, not shown" "$T/shut.err"; }
for _ in $(seq 50); do shown && break; sleep 0.1; done   # the mounted gitfold answering
eq "list mounted: a workspace not open isn't shown" "" "$(awk '$1 == "two"' <<<"$out")"
check "  said, with how to see it" grep -q "1 not open, not shown: .gitfold list -a" "$T/shut.err"
check "  the open one is" grep -q "^agent/one " <<<"$out"
A=$("$BIN" -C "$REPO" list -a 2>/dev/null)
eq "list -a: shown, marked first; the open one unmarked" "two" "$(grep -F '(not open' <<<"$A" | awk '{ print $1 }')"
eq "  --all: the same" "$A" "$("$BIN" -C "$REPO" list --all 2>/dev/null)"
J=$("$BIN" -C "$REPO" list --json 2>/dev/null)
check "list --json: every one, open or not" sh -c "grep -F '\"branch\":\"two\"' | grep -qF '\"open\":false'" <<<"$J"
check "  an open one" sh -c "grep -F '\"branch\":\"agent/one\"' | grep -qF '\"open\":true'" <<<"$J"
# Not told which are open (a gitfold mounted that doesn't answer): all shown.
mv "$COMMON/gitfold/.control" "$T/control.aside"
N=$("$BIN" -C "$REPO" list 2>/dev/null)
eq "list, the mounted gitfold not answering: all shown" "$(awk '{ print $1 }' <<<"$A")" "$(awk '{ print $1 }' <<<"$N")"
eq "  none marked" "" "$(grep 'not open' <<<"$N")"
mv "$T/control.aside" "$COMMON/gitfold/.control"
unmount_fs
}

remove() {
check "uncommitted changes refused" fails "$BIN" -C "$REPO" remove agent/one
out=$("$BIN" -C "$REPO" remove agent/one 2>&1); eq "refusal lists the paths" yes "$(grep -q new.txt <<<"$out" && echo yes)"
check "clean workspace removed" "$BIN" -C "$REPO" remove two
check "its state is gone" test ! -e "$COMMON/gitfold/two" -a ! -e "$COMMON/worktrees/gitfold-ws-two"
check "its base ref is gone" fails git -C "$REPO" rev-parse -q --verify refs/gitfold/two
check "its commits stay" test "$(R log -1 --format=%s two)" = x
check "branch deletable now" R branch -D two
check "--force discards changes" "$BIN" -C "$REPO" remove agent/one --force
check "state gone" test ! -e "$COMMON/gitfold/agent%2Fone"
check "unknown workspace refused" fails "$BIN" -C "$REPO" remove nope
eq "list empty again" "no workspaces" "$("$BIN" -C "$REPO" list 2>/dev/null)"
}

prune() {
check "snapshot registration exists" sh -c "ls '$COMMON/worktrees' | grep -q '^gitfold-@'"
mkdir "$COMMON/worktrees/gitfold-0123456789ab"   # named after its commit, before 0.7
echo "managed by gitfold" >"$COMMON/worktrees/gitfold-0123456789ab/locked"
mkdir "$COMMON/worktrees/gitfold-@user"   # the user's, named alike
echo "$T/elsewhere/.git" >"$COMMON/worktrees/gitfold-@user/gitdir"
chmod 000 "$COMMON/worktrees"
out=$("$BIN" -C "$REPO" prune 2>&1); rc=$?
chmod 755 "$COMMON/worktrees"
eq "registrations that can't be read: an error, not \"removed 0\"" "1 no" "$rc $(grep -q 'removed 0' <<<"$out" && echo yes || echo no)"
check "prune" "$BIN" -C "$REPO" prune
check "snapshot registrations gone" sh -c "! ls '$COMMON/worktrees' 2>/dev/null | grep -v '^gitfold-@user$' | grep -q '^gitfold-'"
check "not one gitfold didn't make" test -d "$COMMON/worktrees/gitfold-@user"
check "nor removed as snapshot @user" fails "$BIN" -C "$REPO" remove @user
check "it stays" test -f "$COMMON/worktrees/gitfold-@user/gitdir"
rm -r "$COMMON/worktrees/gitfold-@user"
check "git worktree list is clean" test "$(git -C "$REPO" worktree list | wc -l)" = 1
mount_fs
check "snapshot reopens after prune" test -f "$MNT/@HEAD/a.txt"
check "workspace reopens after remove" test -f "$MNT/agent/one/d/b.txt"
unmount_fs
}

# One section, sharing a repository, workspaces and a mount:
# Branches made, listed, used from anywhere, then removed and pruned:
story() { branch; list; the_repository_from_the_current_director; remove; prune; }

changes_edge_cases() {
R branch ch; R branch fresh
mount_fs
WC=$MNT/ch
rm -r "$WC/d"; echo x >"$WC/d"                  # a file where the base has a directory
ln -s a.txt "$WC/link"; chmod +x "$WC/a.txt"
echo '*.log' >"$WC/.gitignore"; echo l >"$WC/x.log"
echo t >"$WC/t	b"
EXPECT=$(printf 'A\t.gitignore\nM\ta.txt\nA\td\nD\td/b.txt\nD\td/c.txt\nA\tlink\nA\t"t\\tb"')
eq "file over a directory, symlink, exec bit, ignored file left out, quoted tab" "$EXPECT" "$("$BIN" -C "$REPO" changes ch 2>&1)"
eq "-z leaves the path as is" "yes" "$("$BIN" -C "$REPO" changes -z ch | tr '\0' '\n' | grep -qx "A	t	b" && echo yes)"
printf 'a\0b' >"$WC/bin"
eq "--stat: an exec bit only, a binary file, a file over a directory, a symlink" "M	0	0	a.txt
A	-	-	bin
A	1	0	d
D	0	1	d/b.txt
A	1	0	link" "$("$BIN" -C "$REPO" changes --stat ch 2>&1 | grep -E '	(a\.txt|bin|d|d/b\.txt|link)$')"
rm "$WC/bin"
eq "a branch never opened has no changes" "" "$("$BIN" -C "$REPO" changes fresh 2>&1)"
check "an invalid name refused" fails "$BIN" -C "$REPO" changes ..
unmount_fs
R update-ref refs/heads/ch "$(R commit-tree "ch^{tree}" -p ch -m moved)"
out=$("$BIN" -C "$REPO" changes ch 2>&1 >/dev/null)
eq "a branch moved since: a note on stderr" yes "$(grep -q 'base behind the branch tip' <<<"$out" && echo yes)"
eq "  unmounted, it says to mount" yes "$(grep -q "(mount to update)" <<<"$out" && echo yes)"
mount_fs
out=$("$BIN" -C "$REPO" changes ch 2>&1 >/dev/null)
eq "  mounted, no advice to mount: the mount catches up" yes "$([[ -z $out || $out == *"(the mount catches up)"* ]] && echo yes)"
unmount_fs
find "$COMMON/gitfold/ch" -exec touch -h -d '3 days ago' {} +; touch -d '3 days ago' "$COMMON/logs/refs/heads/ch"
eq "list: nothing changed for 3 days" 3d "$("$BIN" -C "$REPO" list 2>&1 | awk '$1 == "ch" { print $6 }')"
R update-ref -m commit refs/heads/ch "$(R commit-tree "ch^{tree}" -p ch -m again)"
eq "a commit alone (the branch's reflog) counts" yes "$("$BIN" -C "$REPO" list 2>&1 | awk '$1 == "ch" { print ($6 ~ /^[0-9]+s$/ ? "yes" : $6) }')"
}

# Commits on branch $1, without a work tree: $2 = PATH=CONTENT to write,
# -PATH to delete, each in turn.
commit_to() {
    local b=$1 idx=$T/commit-index blob change; shift
    GIT_INDEX_FILE=$idx R read-tree "$b"
    for change in "$@"; do
        case $change in
            -*) GIT_INDEX_FILE=$idx R update-index --force-remove "${change#-}" ;;
            *) blob=$(printf '%s\n' "${change#*=}" | R hash-object -w --stdin)
               GIT_INDEX_FILE=$idx R update-index --add --cacheinfo "100644,$blob,${change%%=*}" ;;
        esac
    done
    R update-ref "refs/heads/$b" "$(R commit-tree "$(GIT_INDEX_FILE=$idx R write-tree)" -p "$b" -m c)"
}

changes_of_paths() {
R branch done; commit_to done d/c.txt=merged; R merge -q --ff-only done
R branch api; commit_to api d/b.txt=api dx=x 's*r=glob' sar=s
R branch ui api; R config branch.ui.gitfoldParent refs/heads/api; commit_to ui a.txt=ui
R branch mv; commit_to mv -d/c.txt e/c.txt=merged
R branch old; commit_to old x.txt=old; R branch orphan old; commit_to orphan y.txt=o
R config branch.orphan.gitfoldParent refs/heads/old; R branch -D -q old
mount_fs
echo more >>"$MNT/api/d/c.txt"; echo more >>"$MNT/ui/a.txt"
gfc() { "$BIN" -C "$REPO" changes "$@" 2>&1; }
eq "a directory: everything below it, committed and uncommitted, by path (not dx; done is merged)" "api	committed	d/b.txt
api	uncommitted	d/c.txt
mv	committed	d/c.txt" "$(gfc -- d)"
eq "a child: only its own commits (not api's d/b.txt), and its workspace" "ui	committed	a.txt
ui	uncommitted	a.txt" "$(gfc -- a.txt d/b.txt | grep '^ui')"
eq "a parent gone: its commits count against main" "orphan	committed	x.txt
orphan	committed	y.txt" "$(gfc -- x.txt y.txt)"
eq "a rename: both sides" "api	uncommitted	d/c.txt
mv	committed	d/c.txt
mv	committed	e/c.txt" "$(gfc -- d/c.txt e)"
eq "paths taken literally" "api	committed	s*r" "$(gfc -- 's*r')"
eq "relative to the current directory, in a workspace" "api	committed	d/b.txt" "$(cd "$MNT/api/d" && "$BIN" changes -- b.txt 2>&1)"
eq "and in the repository's work tree" "api	committed	d/b.txt" "$(cd "$REPO/d" && "$BIN" changes -- ../d/b.txt 2>&1)"
eq "an absolute path" "api	committed	d/b.txt" "$(cd "$MNT/api/d" && "$BIN" changes -- "$MNT/api/d/b.txt" 2>&1)"
eq "from the mount root: from the top of the work tree" "api	committed	d/b.txt" "$(cd "$MNT" && "$BIN" changes -- d/b.txt 2>&1)"
eq "from a view's subdirectory: relative to it" "api	committed	d/b.txt" "$(cd "$MNT/@live/api/d" && "$BIN" changes -- b.txt 2>&1)"
eq "from @committed, above the views: from the top" "api	committed	d/b.txt" "$(cd "$MNT/@committed" && "$BIN" changes -- d/b.txt 2>&1)"
eq "from a snapshot's subdirectory: relative to it" "api	committed	d/b.txt" "$(cd "$MNT/@main/d" && "$BIN" changes -- b.txt 2>&1)"
out=$(cd "$MNT" && "$BIN" changes -- ../x 2>&1); rc=$?
eq "from the mount root, a path out of it: refused by git" "1 fatal:" "$rc ${out%% *}"
eq "list from the mount root: the mounted repository's" "$("$BIN" -C "$REPO" list 2>/dev/null | cut -f1 -d' ')" "$("$BIN" -C "$MNT" list 2>/dev/null | cut -f1 -d' ')"
eq "the root: everything" 11 "$(gfc -- . | wc -l)"
eq "the root from a subdirectory" 11 "$(cd "$MNT/api/d" && "$BIN" changes -- .. 2>&1 | wc -l)"
eq "a directory with a trailing slash" "$(gfc -- d)" "$(gfc -- d/)"
eq "-z: NUL-terminated" "api	committed	d/b.txt|" "$(gfc -z -- d/b.txt | tr '\0' '|')"
R update-ref refs/heads/unrel "$(R commit-tree "$(R mktree </dev/null)" -m unrelated)"
R config branch.api.gitfoldParent refs/heads/unrel
out=$("$BIN" -C "$REPO" changes -- d 2>"$T/err"); rc=$?
eq "no history shared, silently: unrel with main (no parent, gh-pages style), api with its parent unrel" "0 api	uncommitted	d/c.txt
mv	committed	d/c.txt " "$rc $out $(cat "$T/err")"
R config --unset branch.api.gitfoldParent; R branch -D -q unrel
check "overlaps with a global pathspec setting of git's: no literal-pathspec clash" sh -c "GIT_GLOB_PATHSPECS=1 '$BIN' -C '$REPO' overlaps api; [ \$? != 1 ]"
eq "a file with a trailing slash: nothing, committed or not, as git" "" "$(gfc -- a.txt/)"
echo n >"$MNT/api/n"; mkdir "$MNT/ui/n"; echo m >"$MNT/ui/n/m"
eq "a file in one workspace, a directory of that name in another" "api	uncommitted	n
ui	uncommitted	n/m" "$(gfc -- n)"
eq "and with a trailing slash, only the directory's" "ui	uncommitted	n/m" "$(gfc -- n/)"
R config core.splitIndex true
gfc -- n >/dev/null
eq "a split index configured: nothing written into the repository" "" "$(ls "$COMMON" | grep sharedindex)"
R config --unset core.splitIndex
out=$("$BIN" -C "$REPO" changes -- ../x 2>&1); rc=$?
eq "outside the work tree: refused with git's own words only" "1 1 fatal: no" "$rc $(wc -l <<<"$out") ${out%% *} $(grep -qE 'ls-files|core\.|Error' <<<"$out" && echo yes || echo no)"
unmount_fs
cp "$COMMON/gitfold/api/base" "$T/api.base"; echo bad >"$COMMON/gitfold/api/base"
out=$("$BIN" -C "$REPO" changes -- d 2>"$T/err"); rc=$?
eq "a workspace that can't be read: skipped, said, the rest printed (exit 1)" "1 yes mv	committed	d/c.txt" "$rc $(grep -q 'skipping workspace api' "$T/err" && echo yes) $(grep mv <<<"$out")"
out=$("$BIN" -C "$REPO" overlaps ui --against-workspaces --writes 2>"$T/err"); rc=$?
eq "overlaps --against-workspaces: skipped too, said; nothing else overlapping, exit 1" "1 yes" "$rc$out $(grep -q 'skipping workspace api' "$T/err" && echo yes)"
cp "$T/api.base" "$COMMON/gitfold/api/base"
git clone -q --depth 1 --no-single-branch "file://$REPO" "$T/shallow" 2>/dev/null; git -C "$T/shallow" branch -q api origin/api
out=$("$BIN" -C "$T/shallow" changes -- d 2>&1); rc=$?
eq "a shallow clone: no history in common may be cut off, so said (exit 1)" "1 yes" "$rc $(grep -q 'skipping branch api' <<<"$out" && echo yes)"
R config core.worktree "$REPO"
eq "core.worktree set, from a subdirectory" "api	committed	d/b.txt" "$(cd "$REPO/d" && "$BIN" changes -- b.txt 2>&1)"
R config --unset core.worktree
R branch -m main trunk
out=$("$BIN" -C "$REPO" changes -- a.txt 2>"$T/err"); rc=$?
eq "no main branch: a note, then uncommitted changes only (unmounted)" "0 ui	uncommitted	a.txt yes" "$rc $out $(grep -q 'no main branch' "$T/err" && echo yes)"
}

branch_with_changes_a_fork() {
R branch fk; R branch nv; R branch sl/x
mount_fs
WF=$MNT/fk
echo changed >>"$WF/a.txt"; rm "$WF/d/b.txt"; echo new >"$WF/new.txt"; echo staged >"$WF/staged.txt"
G "$WF" add staged.txt
eq "fork while mounted" "created branch fk2 at fk, with its uncommitted changes; open it as $MNT/fk2" "$("$BIN" -C "$REPO" branch -w --from fk fk2 2>&1)"
eq "a plain branch while mounted: opened at its path" "created branch plainb; open it as $MNT/plainb" "$("$BIN" -C "$REPO" branch plainb 2>&1)"
eq "the fork has the same changes" "$("$BIN" -C "$REPO" changes fk)" "$("$BIN" -C "$REPO" changes fk2 2>&1)"
eq "and the same git status, staged file included" "$(git -C "$WF" status --porcelain)" "$(git -C "$MNT/fk2" status --porcelain 2>&1)"
eq "the same content" "$(cat "$WF/a.txt")" "$(cat "$MNT/fk2/a.txt")"
eq "the branch starts at the source's tip" "$(R rev-parse fk)" "$(R rev-parse fk2)"
echo more >>"$MNT/fk2/a.txt"
eq "then each changes on its own" "a
changed" "$(cat "$WF/a.txt")"
check "a fork onto an existing branch refused" fails "$BIN" -C "$REPO" branch -w --from fk fk2
out=$("$BIN" -C "$REPO" branch -w --from fk fk 2>&1)
eq "a fork into itself refused" yes "$(grep -q "created from itself" <<<"$out" && echo yes)"
check "a fork of an unknown branch refused" fails "$BIN" -C "$REPO" branch -w --from nope fk9
check "a fork of a snapshot refused" fails "$BIN" -C "$REPO" branch -w --from @HEAD fk9
eq "a branch never opened: just the branch" "created branch nv2 at nv (it had no workspace yet: no changes to copy); open it as $MNT/nv2" "$("$BIN" -C "$REPO" branch -w --from nv nv2 2>&1)"
check "nv2 exists" git -C "$REPO" rev-parse -q --verify refs/heads/nv2
echo s >>"$MNT/sl/x/a.txt"; chmod +x "$MNT/sl/x/d/c.txt"
eq "names with slashes" "created branch sl/y at sl/x, with its uncommitted changes; open it as $MNT/sl/y" "$("$BIN" -C "$REPO" branch -w --from sl/x sl/y 2>&1)"
eq "mode and mtime kept" "$(stat -c '%a %Y' "$MNT/sl/x/d/c.txt")" "$(stat -c '%a %Y' "$MNT/sl/y/d/c.txt" 2>&1)"
eq "its git status" "$(git -C "$MNT/sl/x" status --porcelain)" "$(git -C "$MNT/sl/y" status --porcelain 2>&1)"
touch "$COMMON/worktrees/gitfold-ws-fk/MERGE_HEAD"
out=$("$BIN" -C "$REPO" branch -w --from fk fkb 2>&1); rc=$?
eq "a source with a merge in progress refused (exit 4)" "4 yes" "$rc $(grep -q 'in progress' <<<"$out" && echo yes)"
rm "$COMMON/worktrees/gitfold-ws-fk/MERGE_HEAD"
mkdir "$COMMON/worktrees/gitfold-ws-lo"
check "a registration left for the new name refused" fails "$BIN" -C "$REPO" branch -w --from fk lo
check "and left alone" test -d "$COMMON/worktrees/gitfold-ws-lo"
rmdir "$COMMON/worktrees/gitfold-ws-lo"
mkdir "$COMMON/gitfold/lo2"
check "a state directory left for the new name refused" fails "$BIN" -C "$REPO" branch -w --from fk lo2
rmdir "$COMMON/gitfold/lo2"
R update-ref refs/gitfold/lo3 HEAD
out=$("$BIN" -C "$REPO" branch -w --from fk lo3 2>&1)
eq "a pin left alone: refused, saying how to delete it" yes "$(grep -q 'git update-ref -d refs/gitfold/lo3' <<<"$out" && echo yes)"
R update-ref -d refs/gitfold/lo3
check "no copied index left in a fork's state" test ! -e "$COMMON/gitfold/fk2/.index"
out=$("$BIN" -C "$REPO" branch -w --from nope fk9 2>&1); rc=$?
eq "an unknown source: exit code 3" 3 "$rc"
chmod 000 "$WF/new.txt"
eq "a file its owner can't read is copied" "created branch fk4 at fk, with its uncommitted changes; open it as $MNT/fk4" "$("$BIN" -C "$REPO" branch -w --from fk fk4 2>&1)"
eq "with its mode, in both" "0 0" "$(stat -c %a "$WF/new.txt") $(stat -c %a "$MNT/fk4/new.txt" 2>&1)"
chmod 644 "$WF/new.txt" "$MNT/fk4/new.txt"
eq "and its content" new "$(cat "$MNT/fk4/new.txt")"
G "$WF" update-index --split-index
eq "a split index: forked with its shared index" "created branch fk5 at fk, with its uncommitted changes; open it as $MNT/fk5" "$("$BIN" -C "$REPO" branch -w --from fk fk5 2>&1)"
eq "git status works there" "$(git -C "$WF" status --porcelain)" "$(git -C "$MNT/fk5" status --porcelain 2>&1)"
G "$WF" update-index --no-split-index
check "a fork named HEAD refused" fails "$BIN" -C "$REPO" branch -w --from fk HEAD
check "and no branch HEAD made" fails git -C "$REPO" rev-parse -q --verify refs/heads/HEAD
out=$("$BIN" -C "$REPO" branch -w fk9 2>&1)
eq "outside a workspace, -w asks for --from" yes "$(grep -q 'name the source with --from' <<<"$out" && echo yes)"
unmount_fs
R config branch.fk.gitfoldPrewarm none
eq "fork unmounted" "created branch fk3 at fk, with its uncommitted changes; open it as <mountpoint>/fk3" "$("$BIN" -C "$REPO" branch -w --from fk fk3 2>&1)"
eq "  its index keeps the source's mtime (git tells racily clean entries by it)" \
    "$(stat -c %.9Y "$COMMON/worktrees/gitfold-ws-fk/index")" "$(stat -c %.9Y "$COMMON/worktrees/gitfold-ws-fk3/index")"
eq "the prewarm mode comes along" none "$(R config --get branch.fk3.gitfoldPrewarm)"
eq "the same changes" "$("$BIN" -C "$REPO" changes fk)" "$("$BIN" -C "$REPO" changes fk3 2>&1)"
eq "unmounted, names with slashes" "created branch sl/z at sl/x, with its uncommitted changes; open it as <mountpoint>/sl/z" "$("$BIN" -C "$REPO" branch -w --from sl/x sl/z 2>&1)"
mount_fs
eq "and once mounted, the same git status" "$(git -C "$WF" status --porcelain)" "$(git -C "$MNT/fk3" status --porcelain 2>&1)"
eq "sl/z too (its registration found the mount from sl/x's)" "$(git -C "$MNT/sl/x" status --porcelain)" "$(git -C "$MNT/sl/z" status --porcelain 2>&1)"
unmount_fs
R branch cw
mount_fs
echo here >"$MNT/cw/here.txt"
eq "in a workspace, -w alone copies that one" "created branch cw2 at cw, with its uncommitted changes; open it as $MNT/cw2" "$(cd "$MNT/cw" && "$BIN" branch -w cw2 2>&1)"
eq "with its changes" "A	here.txt" "$("$BIN" -C "$REPO" changes cw2 2>&1)"
check "-w with --from a revision, not a branch, refused" fails "$BIN" -C "$REPO" branch -w --from HEAD cw3
unmount_fs
}

leftover_state_of_a_deleted_branch() {
check "branch five" "$BIN" -C "$REPO" branch five
mount_fs; ls "$MNT/five" >/dev/null; unmount_fs
R update-ref -d refs/heads/five            # deleted behind gitfold's back
check "recreating it refused" fails "$BIN" -C "$REPO" branch five
check "remove the leftover" "$BIN" -C "$REPO" remove five --force
check "recreating it works then" "$BIN" -C "$REPO" branch five
}

the_lock_leaves_nothing_behind() {
git init -q "$T/plain"; G "$T/plain" commit -q --allow-empty -m e
check "prune of a repository without gitfold state" "$BIN" -C "$T/plain" prune
check "creates nothing in it" test ! -e "$T/plain/.git/gitfold"
# Where directories can't be flocked (NFS): the lock file, made and locked.
export GITFOLD_TEST_LOCK_FILE=1
check "the lock file where directories can't be locked" "$BIN" -C "$T/plain" prune
check "  made" test -e "$T/plain/.git/gitfold/.lock"
flock "$T/plain/.git/gitfold/.lock" sleep 3 & HELD=$!
sleep 0.3
check "  held by another: refused" fails "$BIN" -C "$T/plain" prune
wait $HELD
check "  free again" "$BIN" -C "$T/plain" prune
unset GITFOLD_TEST_LOCK_FILE
}

remove_while_mounted() {
R branch live1; R branch live2; R branch nsx/live3; R branch live4; R branch live5
# Many files, for removals racing lookups below.
git init -q "$T/many"; mkdir "$T/many/d"
for i in $(seq 3000); do echo $i >"$T/many/d/f$i"; done
G "$T/many" add -A; G "$T/many" commit -qm many; R fetch -q "$T/many" HEAD:many
MAIN=$(R rev-parse main)
SNAPREG=$COMMON/worktrees/gitfold-@main
mount_fs
cat "$MNT/live5/a.txt" >/dev/null   # stored, not open in the next mount
unmount_fs
mount_fs
check "remove a stored workspace that isn't open" "$BIN" -C "$REPO" remove live5
check "its state is gone too" test ! -e "$COMMON/gitfold/live5"
cat "$MNT/live1/a.txt" "$MNT/live2/a.txt" "$MNT/nsx/live3/a.txt" "$MNT/live4/a.txt" "$MNT/@main/a.txt" "$MNT/@$MAIN/a.txt" >/dev/null
check "remove an idle workspace while mounted" "$BIN" -C "$REPO" remove live1
check "it leaves the listing" sh -c "! ls '$MNT' | grep -qx live1"
check "its state is gone" test ! -e "$COMMON/gitfold/live1"
check "its registration and base ref too" sh -c "test ! -e '$COMMON/worktrees/gitfold-ws-live1' && ! git -C '$REPO' rev-parse -q --verify refs/gitfold/live1"
echo x >>"$MNT/live2/a.txt"
check "uncommitted changes refused" fails "$BIN" -C "$REPO" remove live2
check "the refused workspace stays usable" sh -c "echo y >>'$MNT/live2/a.txt' && grep -q y '$MNT/live2/a.txt'"
check "and in the listing" sh -c "ls '$MNT' | grep -qx live2"
out=$(cd "$MNT/live2" && "$BIN" -C "$REPO" remove live2 --force 2>&1)
eq "removing the workspace it runs in refused" yes "$(grep -q 'in use' <<<"$out" && echo yes)"
check "--force discards changes" "$BIN" -C "$REPO" remove live2 --force
( cd "$MNT/nsx/live3" && exec sleep 30 ) & HOLDER=$!
for _ in $(seq 100); do [ "$(cat /proc/$HOLDER/comm 2>/dev/null)" = sleep ] && break; sleep 0.02; done
out=$("$BIN" -C "$REPO" remove nsx/live3 2>&1)
eq "a workspace in use refused, naming the process" yes "$(grep -q 'sleep 30' <<<"$out" && echo yes)"
kill $HOLDER; wait $HOLDER 2>/dev/null
check "removed once the process left" "$BIN" -C "$REPO" remove nsx/live3
check "it leaves its namespace" sh -c "! ls '$MNT/nsx' | grep -qx live3"
out=$("$BIN" -C "$REPO" remove @main 2>&1)
eq "a snapshot sharing its commit: its own registration removed" yes "$(grep -q 'removed the registration' <<<"$out" && test ! -e "$SNAPREG" && echo yes)"
check "the snapshot leaves the listing" sh -c "! ls '$MNT' | grep -qx @main"
check "the other name still works" test -f "$MNT/@$MAIN/a.txt"
check "with its registration" git -C "$MNT/@$MAIN" status --porcelain
check "removing it removes its registration" "$BIN" -C "$REPO" remove "@$MAIN"
check "registration gone" test ! -e "$COMMON/worktrees/gitfold-@$MAIN"
check "a missing workspace refused" fails "$BIN" -C "$REPO" remove nonexistent
for name in .. . ""; do
    check "'$name' refused while mounted" fails "$BIN" -C "$REPO" remove "$name"
done
check "and nothing deleted" sh -c "test -d '$COMMON/objects' && test -d '$COMMON/gitfold/live4'"
( exec 9<"$MNT/live4/a.txt"; exec sleep 30 ) & HOLDER=$!
for _ in $(seq 100); do [ "$(cat /proc/$HOLDER/comm 2>/dev/null)" = sleep ] && break; sleep 0.02; done
out=$("$BIN" -C "$REPO" remove live4 2>&1)
eq "a file open in a workspace refuses its removal" yes "$(grep -q 'sleep 30' <<<"$out" && echo yes)"
kill $HOLDER; wait $HOLDER 2>/dev/null
check "removed once it was closed" "$BIN" -C "$REPO" remove live4
out=$("$BIN" -C "$REPO" remove @main 2>&1); rc=$?
eq "a snapshot not open, without a registration: not found (3)" 3 "$rc"
eq "  saying so" yes "$(grep -q 'not open, nothing registered' <<<"$out" && echo yes)"
echo x >>"$MNT/many/d/f1"
( failed=0; for i in $(seq 2 3000); do stat "$MNT/many/d/f$i" >/dev/null 2>&1 || failed=$((failed+1)); done
  echo $failed >"$T/failed" ) & WALK=$!
for _ in 1 2 3 4 5; do "$BIN" -C "$REPO" remove many >/dev/null 2>&1; done
wait $WALK
eq "refused removals don't fail requests racing them" 0 "$(cat "$T/failed")"
missing=0; for i in $(seq 2 3000); do test -e "$MNT/many/d/f$i" || missing=$((missing+1)); done
eq "nor leave files missing" 0 "$missing"
check "a removed workspace opens again, fresh" sh -c "test -f '$MNT/live1/a.txt' && test -z \"\$(git -C '$MNT/live1' status --porcelain)\""
check "a removed snapshot opens again" test -f "$MNT/@main/a.txt"
kill -9 $PID; wait $PID 2>/dev/null
"$BIN" unmount "$MNT" >/dev/null 2>&1
mount_fs
cat "$MNT/many/d/f1" >/dev/null
check "after a crash, the new daemon takes requests (a stale socket replaced)" "$BIN" -C "$REPO" remove many --force
check "it removed it from the mount" sh -c "! ls '$MNT' | grep -qx many"
unmount_fs
check "a snapshot registration removed unmounted" sh -c "'$BIN' -C '$REPO' remove @main && test ! -e '$SNAPREG'"
OLDREG=$COMMON/worktrees/gitfold-$(R rev-parse main | cut -c1-12)
mkdir "$OLDREG"; echo "managed by gitfold" >"$OLDREG/locked"
check "one made before 0.7 removed unmounted" sh -c "'$BIN' -C '$REPO' remove @main && test ! -e '$OLDREG'"
R branch stale
mount_fs
ls "$MNT/@stale" >/dev/null
unmount_fs
STALE=$COMMON/worktrees/gitfold-@stale
echo x >"$STALE/ORIG_HEAD"; mkdir -p "$STALE/logs"; echo x >"$STALE/logs/HEAD"
# HEAD moved by git in it (a commit made there): still registered for its commit.
R rev-parse main >"$STALE/HEAD"
mount_fs
ls "$MNT/@stale" >/dev/null
check "HEAD moved in a snapshot: git's files kept" test -e "$STALE/ORIG_HEAD"
unmount_fs
R update-ref refs/heads/stale "$(R commit-tree "stale^{tree}" -p stale -m moved)"
mount_fs
ls "$MNT/@stale" >/dev/null
check "a name registered again for another commit: git's leftovers gone" test ! -e "$STALE/ORIG_HEAD"
check "the reflog kept" test -e "$STALE/logs/HEAD"
eq "registered for the new commit" "$(R rev-parse stale)" "$(cat "$STALE/HEAD")"
unmount_fs
check "'..' refused unmounted" fails "$BIN" -C "$REPO" remove ..
check "remove live1" "$BIN" -C "$REPO" remove live1
}

remove_exit_codes_check_wait() {
R branch ec1; R branch ec2
code() { "$@" >/dev/null 2>&1; echo $?; }
eq "not found: exit code 3" 3 "$(code "$BIN" -C "$REPO" remove nope)"
eq "--check of a missing workspace: 3" 3 "$(code "$BIN" -C "$REPO" remove nope --check)"
for cmd in "changes nope" "changes bad..name" "prewarm nope meta" "track-reads nope on" "send nope hi"; do
    eq "$cmd: exit code 3 as everywhere" 3 "$(code "$BIN" -C "$REPO" $cmd)"
done
flock "$COMMON" sleep 2 & HOLD=$!
sleep 0.3
eq "the lock held by another command: in use, exit 5" 5 "$(code "$BIN" -C "$REPO" remove nope)"
eq "--wait retries until it is free" 3 "$(code "$BIN" -C "$REPO" remove nope --wait 10)"
wait $HOLD
mount_fs
cat "$MNT/ec1/a.txt" >/dev/null
unmount_fs
eq "--check unmounted: 0" 0 "$(code "$BIN" -C "$REPO" remove ec1 --check)"
check "and nothing removed" test -d "$COMMON/gitfold/ec1"
mount_fs
cat "$MNT/ec1/a.txt" "$MNT/ec2/a.txt" "$MNT/@main/a.txt" >/dev/null
echo x >>"$MNT/ec2/a.txt"
eq "mounted, not found: 3" 3 "$(code "$BIN" -C "$REPO" remove nope)"
eq "uncommitted changes: 4" 4 "$(code "$BIN" -C "$REPO" remove ec2)"
eq "--check of a workspace with changes: 4" 4 "$(code "$BIN" -C "$REPO" remove ec2 --check)"
( cd "$MNT/ec2" && exec sleep 60 ) & HOLDER=$!
for _ in $(seq 100); do [ "$(cat /proc/$HOLDER/comm 2>/dev/null)" = sleep ] && break; sleep 0.02; done
out=$("$BIN" -C "$REPO" remove ec2 --check 2>&1); rc=$?
eq "--check of changes in a workspace in use: 4" 4 "$rc"
eq "and it reports both" yes "$(grep -q uncommitted <<<"$out" && grep -q "in use" <<<"$out" && echo yes)"
kill $HOLDER; wait $HOLDER 2>/dev/null
eq "--check of a removable workspace: 0" 0 "$(code "$BIN" -C "$REPO" remove ec1 --check)"
check "--check removes nothing" sh -c "test -d '$COMMON/gitfold/ec1' && ls '$MNT' | grep -qx ec1"
eq "--check of a snapshot: 0" 0 "$(code "$BIN" -C "$REPO" remove @main --check)"
check "and leaves it open" sh -c "ls '$MNT' | grep -qx @main"
( cd "$MNT/ec1" && exec sleep 60 ) & HOLDER=$!
for _ in $(seq 100); do [ "$(cat /proc/$HOLDER/comm 2>/dev/null)" = sleep ] && break; sleep 0.02; done
eq "in use: 5" 5 "$(code "$BIN" -C "$REPO" remove ec1)"
eq "--check of a workspace in use: 5" 5 "$(code "$BIN" -C "$REPO" remove ec1 --check)"
check "the refusal's kind isn't shown" sh -c "! '$BIN' -C '$REPO' remove ec1 2>&1 | grep -q refusal:"
eq "--wait gives up: 5" 5 "$(code "$BIN" -C "$REPO" remove ec1 --wait 1)"
( "$BIN" -C "$REPO" remove ec1 --wait 30 >/dev/null 2>&1; echo $? >"$T/waited" ) & WAITER=$!
sleep 1
kill $HOLDER; wait $HOLDER 2>/dev/null
wait $WAITER
eq "--wait retries until it is free" 0 "$(cat "$T/waited")"
check "and it is gone" test ! -e "$COMMON/gitfold/ec1"
unmount_fs
eq "unmounted, changes: 4" 4 "$(code "$BIN" -C "$REPO" remove ec2)"
check "remove ec2 --force" "$BIN" -C "$REPO" remove ec2 --force
}

section "branch, list, the current directory, remove, prune" story
section "changes: edge cases" changes_edge_cases
section "changes -- PATH: who is changing it" changes_of_paths
section "branch --with-changes (a fork)" branch_with_changes_a_fork
section "leftover state of a deleted branch" leftover_state_of_a_deleted_branch
section "the lock leaves nothing behind" the_lock_leaves_nothing_behind
section "remove while mounted" remove_while_mounted
section "remove: exit codes, --check, --wait" remove_exit_codes_check_wait
finish
