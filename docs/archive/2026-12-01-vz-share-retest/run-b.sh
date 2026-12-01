#!/bin/bash
# Join calibration, then cases 1 and 4 (2026-11-19-shared-git-probe) and the
# host add/commit case (2026-11-19-share-writable-git) through the shim, from
# scratch copies of the archived script directories.
S=$(cd "$(dirname "$0")" && pwd); . "$S/env.sh"; export PATH="$S/bin:$PATH"
A=/Users/adam/code/pinfold/.claude/worktrees/vz-measurements/docs/archive
L=$S/logs; mkdir -p $L
rm -rf $S/sg $S/hc; cp -R $A/2026-11-19-shared-git-probe $S/sg; cp -R $A/2026-11-19-share-writable-git $S/hc
rm -rf $S/sg/logs/* $S/hc/logs/*
export PFS_CT=pf PFS_ROOT=$PF_ROOT PFS_GROOT=$PF_ROOT
cd $PF_ROOT
for i in $(seq 20); do
  t0=$(perl -MTime::HiRes=time -e 'printf "%.3f",time')
  GIT_OPTIONAL_LOCKS=0 $PF_BIN -- true </dev/null
  t1=$(perl -MTime::HiRes=time -e 'printf "%.3f",time'); echo "$t1-$t0" | bc
done > $L/join-latency.log
cd $S/sg
for v in base status agent; do python3 c1.py $v 10 $L/c1-$v.jsonl 0 0.25 0.5 1.0 2.0 >/dev/null; done
python3 c1.py waitvis 20 $L/c1-waitvis.jsonl 0 >/dev/null
python3 c1.py waitvis1 20 $L/c1-waitvis1.jsonl 0 >/dev/null
for m in none hostpoll starship nolocks ol0 status1 status5 log diffstat guestloop guestpoll; do
  python3 c4.py $m 3 30 $L/c4-$m.jsonl >/dev/null
done
cd $S/hc && python3 hc.py 3 30 $L/hc.jsonl >/dev/null
echo done
