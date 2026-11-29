# VZ balloon controller under the release build

2026-11-29. The rest of pre-implementation check 8 (#515), after cached
disks fixed the guest corruption (2026-11-29-vz-disk-caching.md). Raw
logs: `~/code/pinfold-runtime-study-2026-11-27/vzcorrupt/runs/ctl-cached/`.

One run: the registry-research-toolkit release catalog build, 20 GiB
guest, 8 vCPU, cached disks with full sync, balloon on, the spec's
controller (margin 512 MiB, idle window 5 s, PSI skip above 5, relaxed
margin 2048 MiB on sustained normal, never full size), as prototyped. The build was
followed by 300 s of idle. Natural host pressure only: 39 of 838 samples
at warn, minimum free 36%, no host swapouts.

| Criterion (written before the runs) | Result |
|---|---|
| Build completes | Pass: rc=0, no console faults, no OOM kill |
| No stall: PSI full avg10 > 10 for 60 s, or any > 40 | Pass: longest span above 10 was 14 s; maximum 22.7 |
| Wall time within 25% of balloon off | Inconclusive: 517 s against 397 and 501 s for the two matched balloon-off runs (cached, full sync) |
| Reclaim: mean footprint above use plus margin ≤ 1 GiB, over 60 samples from 60 s after the last shrink | Inconclusive: the run ended 60 s after that shrink. One shrink at warn cut the footprint from 8952 to 2536 MiB within 30 s; the last 60 samples average 1879 MiB above use plus margin, measured partly after the target relaxed |

Two observations:

- **A growing guest was shrunk.** At warn onset (74 s) the controller set
  the target to use plus margin while the build was still growing. The
  footprint fell from 10554 to 8873 MiB by the next sample, and the
  guest deflated on OOM 7 s later; the controller re-set the target.
  The prototype's rolling five-second rule allowed a shrink at a fresh
  peak; the spec's rule, which shrinks only memory the guest freed, does
  not. The spec is unchanged.
- **Reclaim waits for pressure, by design.** After the build the guest
  used about 300 MiB, but the footprint stayed at 8952 MiB for 250 s
  while the host stayed at normal. The first warn shrank it to 2536 MiB.

Check 8's safety criteria pass: under the balloon the build completed
without faults or a long stall. Its tuning criteria (wall time, reclaim
depth) are inconclusive in one run. Decision: they are deferred to the
controller's implementation and measured there (https://github.com/adamaltmejd/pinfold/issues/525), since only the
safety criteria could block the design.
