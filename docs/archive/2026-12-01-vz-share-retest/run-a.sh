#!/bin/bash
# stale-timing.py three times, git-heal.sh three reps, through the shim.
S=$(cd "$(dirname "$0")" && pwd); . "$S/env.sh"; export PATH="$S/bin:$PATH"
A=/Users/adam/code/pinfold/.claude/worktrees/vz-measurements/docs/archive/2026-11-11-apple-share-probe
L=$S/logs; mkdir -p $L
for r in 1 2 3; do python3 $A/stale-timing.py pf $PF_ROOT st$r > $L/timing-r$r.log 2>&1; done
for r in 1 2 3; do echo "== rep $r"; bash $A/git-heal.sh pf $PF_ROOT heal$r 0 0 0.5 1 2; done > $L/git-heal.log 2>&1
echo done
