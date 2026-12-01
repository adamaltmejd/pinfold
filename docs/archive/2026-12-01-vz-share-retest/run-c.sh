#!/bin/bash
# The two #281 cases that run in a project whose root is the repository, so
# the box uses pinfold's own safe.directory and the user's path, no probe
# environment. Usage: run-c.sh LOGDIR
#   index: host `touch a; git status` (index replaced, checked per trial),
#          then after D s one box exec of `git status` and `git diff --cached`;
#          afterwards the host's own status and staged diff.
#   commit: the 2026-11-11 first probe repeated: host commit, then at once a
#          box commit in a fresh exec, primed (box `git log -1` just before
#          the host commit) or unprimed.
S=$(cd "$(dirname "$0")" && pwd); . "$S/env.sh"
L=$1; mkdir -p "$L"
P=$S/proj2; rm -rf "$P"; mkdir -p "$P"; cd "$P" || exit 1
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=host GIT_AUTHOR_EMAIL=h@x GIT_COMMITTER_NAME=host GIT_COMMITTER_EMAIL=h@x
unset GIT_OPTIONAL_LOCKS
git init -q -b main; echo a0 > a; echo b0 > b; git add a b; git commit -qm c0
VISUAL=true EDITOR=true "$PF_BIN" config edit >/dev/null 2>&1
"$PF_BIN" start </dev/null || exit 1
ID="-c user.name=guest -c user.email=g@x"
box() { GIT_OPTIONAL_LOCKS=0 "$PF_BIN" -- sh -c "$1" </dev/null 2>&1; }
ts() { perl -MTime::HiRes=time -e 'printf "%.3f",time'; }

{
for d in 0 0.5 1 2; do for t in $(seq 10); do
  # touch, then 1.1 s so the index entry is not racily clean, then the box
  # prime, so the host replace lands within the box's last lookup window.
  touch a; sleep 1.1
  box "git status --porcelain >/dev/null; git log -1 >/dev/null" >/dev/null
  x=$(stat -f %i .git/index)
  git status --porcelain >/dev/null; y=$(stat -f %i .git/index)
  t0=$(ts); sleep $d
  out=$(box "echo st=\$(git status --porcelain 2>&1 | tr '\n' ';'); echo cached=\$(git diff --cached --name-status 2>&1 | tr '\n' ';'); echo log=\$(git log -1 --format=%s 2>&1)")
  t1=$(ts)
  hst=$(git status --porcelain | tr '\n' ';'); hc=$(git diff --cached --name-status | tr '\n' ';')
  fsck=$(git fsck --no-progress >/dev/null 2>&1; echo $?)
  echo "delay=$d trial=$t replaced=$([ "$x" != "$y" ] && echo y || echo n) elapsed=$(echo "$t1-$t0" | bc) box=[$(echo "$out" | tr '\n' ' ')] host_status=[$hst] host_cached=[$hc] fsck=$fsck"
  [ -n "$hst$hc" ] && { git reset -q; echo "  host reset"; }
done; done
} > "$L/index-only.log" 2>&1

[ -n "$INDEX_ONLY" ] || {
for mode in primed unprimed; do for t in $(seq 10); do
  [ $mode = primed ] && box "git status --porcelain >/dev/null; git log -1 >/dev/null" >/dev/null
  echo "h$t" >> b; git commit -qam "host-$mode-$t"; H=$(git rev-parse HEAD)
  t0=$(ts)
  out=$(box "echo g >> g; git add g; git $ID commit -qm guest-$mode-$t; echo rc=\$?")
  t1=$(ts)
  kept=$(git merge-base --is-ancestor "$H" main && echo y || echo n)
  echo "mode=$mode trial=$t elapsed=$(echo "$t1-$t0" | bc) history_kept=$kept head=$(git log -1 --format='%s parents=%P' main) tree=[$(git ls-tree --name-only main | tr '\n' ' ')] status=[$(git status --porcelain | tr '\n' ';')] fsck=$(git fsck --no-progress >/dev/null 2>&1; echo $?) box=[$(echo "$out" | tr '\n' ' ')]"
  tree=$(git ls-tree --name-only main | tr '\n' ' ')
  if [ $kept = n ] || [ "$tree" != "a b g " ] || [ -n "$(git status --porcelain)" ]; then
    git reset -q --hard "$H"; echo "  reset main to the host commit"
  fi
  sleep 1.5
done; done
} > "$L/guest-commit-repeat.log" 2>&1
"$PF_BIN" stop </dev/null
echo done
