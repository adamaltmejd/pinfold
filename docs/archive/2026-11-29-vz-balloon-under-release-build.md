# VZ balloon controller under the release build

2026-11-29. The rest of pre-implementation check 8 (#515), after cached
disks fixed the guest corruption (2026-11-29-vz-disk-caching.md). Raw
logs: `~/code/pinfold-runtime-study-2026-11-27/vzcorrupt/runs/ctl-cached/`.

One run: the registry-research-toolkit release catalog build, 20 GiB
guest, 8 vCPU, cached disks with full sync, balloon on, the spec's
controller (margin 512 MiB, idle window 5 s, PSI skip above 5, relaxed
margin 2048 MiB on sustained normal, never full size). The build was
followed by 300 s of idle. Natural host pressure only: 39 of 838 samples
at warn, minimum free 36%, no host swapouts.

| Criterion (written before the runs) | Result |
|---|---|
| Build completes | rc=0 in 517 s; no console faults, no OOM kill. Balloon off took 397–501 s in three runs |
| No stall: PSI full avg10 > 10 for 60 s, or any > 40 | Longest span above 10 was 14 s; maximum 22.7 |
| Reclaim after idle | One shrink at warn returned 6.4 GiB within 30 s; footprint 2536 MiB against a 2327 MiB allowance |

Two observations:

- **A growing guest was shrunk.** At warn onset (74 s) the controller set
  the target to use plus margin while the build was still growing. The
  guest deflated on OOM 7 s later, and the controller re-set the target.
  Nothing was gained: memory the guest never touched costs the host
  nothing. The spec now shrinks only below the guest's peak since the
  last target.
- **Reclaim waits for pressure, by design.** After the build the guest
  used about 300 MiB, but the footprint stayed at 8952 MiB for 250 s
  while the host stayed at normal. The first warn shrank it to 2536 MiB.

This closes check 8.
