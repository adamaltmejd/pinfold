# VZ balloon controller: the RRT cutover run and a re-shrink trial

Date: 2026-12-01. Issue #525. Follows
`2026-11-29-vz-balloon-under-release-build.md` and the gap probe in
`2026-11-27-runtime-vz-gap-and-formatter.md`.

## Cutover run on RRT

Recorded from the run reported in
https://github.com/adamaltmejd/pinfold/issues/525#issuecomment-7310209710.
Its raw samples were not kept in the repository.

Setup: the registry-research-toolkit project on vz-runtime `5e2d0b79`
plus #549, a 14 GiB guest, 8 vCPU, the shipped controller (margin
512 MiB, idle 5 s, relaxed margin 2048 MiB after 30 s at normal).

Workload, in order:

1. A cold `cargo build --release --workspace` into `/tmp`: 58 s, exit 0,
   maximum RSS 1.3 GiB.
2. 120 s idle at normal host pressure.
3. 120 s of real host pressure from `memory_pressure -l warn`.
4. 120 s idle.

Criterion, from Adam's request of 2026-11-30 on #525: from the first warn
or critical level, the footprint reaches the guest's use plus 1 GiB
within 60 s.

| Phase | Observed |
|---|---|
| Idle after the build, normal | Footprint 5220 MiB, guest use about 293 MiB. Nothing shrinks without pressure, by design. |
| Warn onset, t=199 s | The balloon inflated to about 13.1 GiB within 2 s. The footprint fell from 5220 to 3047 MiB within one sample. |
| Rest of warn (100 s) and after | Footprint held at about 3045 MiB, against use plus 1 GiB of about 1320 MiB. |

**Criterion: fail.** `footprint` put 3011 MiB of the residue in VZ's
guest-memory tag (App-Specific Tag 1). The residue is guest RAM that VZ
did not release, not a disk cache. This matches the gap probe's rule:
VZ frees only ballooned pages the host has already compressed or
swapped. Inferred, not sampled: after 120 s of idle at normal, the freed
build memory was still resident on the host when warn arrived, so the
shrink stranded it.

Safety: the build completed with no faults. PSI was not sampled.

The report does not address the four review concerns from #536 (staged
frees, a deflate between samples, a shrink right after an OOM deflate,
file-backed thrash). It reports one shrink and no fault.

## Re-shrink trial

The question: is the residue released if the shrink is repeated a few
seconds after the inflate, as the gap probe's manual trials did? Scripts
and raw logs: `2026-12-01-vz-balloon-cutover/`.

**Setup.** This Mac (macOS 27.2.1, 24 GiB), pinfold `1d5c1230` built as in
`2026-12-01-vz-share-retest.md`, an 8 GiB box in a scratch project with
private config and state. Other VMs ran on the Mac, among them the RRT
box.

The shipped controller never repeats a shrink: after one, `high` resets
to the guest's use, and nothing lower is wanted until the guest frees
more. So the trial used a scratch build with `retrig.patch`, not
committed. It adds one step after the controller's shrink: N seconds
later, set the target to full, and on the next sample (about 1 s later)
set it back. With N huge the controller is the shipped one. The patch
also logs every target to `targets.log`.

**Workload** (`balloon-trial.sh`): 3000 MiB of random data in
`/dev/shm` (guest use), 4000 MiB of random data written to `/tmp` (page
cache), then the `/dev/shm` file removed. Then `memory_pressure -l warn`
for 90 s and 30 s of idle. The host was sampled each second with
`footprint` on the box's VZ process; the guest's MemAvailable, balloon
size and memory PSI were streamed by one join. A build differs: its
memory is many processes' anonymous pages and compiler output, not one
tmpfs file, and it ran 58 s rather than 10 s.

| Arm | Re-shrink | Warn | Shrink | Footprint (Tag 1) after the shrink | Allowance (box memory minus balloon) | Excess |
|---|---|---|---|---|---|---|
| A1 | off (see below) | natural, about 6 s at the end of the write | within 6 s of the write, to 1021 MiB (no target log) | 4116 MiB | 1021 MiB | about 3.1 GiB |
| A2 | off | the same; `memory_pressure` did not hold it | 4 s after, to 1134 MiB | 3847 MiB | 1134 MiB | about 2.7 GiB |
| B | 10 s, under pressure only | the same | 5 s after, to 1026 MiB | 3679 MiB | 1026 MiB | about 2.6 GiB |
| B2 | 10 s, at any level | the same | 6 s after, to 1021 MiB | 3912 MiB | 1021 MiB | about 2.8 GiB |

In every arm the footprint was about 7448 MiB at the end of the write and
fell within one or two samples of the shrink.

- **The residue reproduces.** All four arms failed the cutover's
  criterion. Use was about 450 MiB, so use plus 1 GiB was about 1.5 GiB,
  against 3.7 to 4.1 GiB of footprint.
- **The re-shrink released nothing (B2).** At 10 s the target went to
  8192 MiB. The guest's balloon read 0 one second later and 7171 MiB the
  second after. Tag 1 read 3913 MiB before and 3913 to 3919 MiB for the
  100 s after. The host was at normal from 3 s after the shrink. The
  compressed part of Tag 1 was not sampled; by the gap probe's rule, little
  had been compressed for VZ to free. The restore lasted about 1 s; the
  gap probe's successful restores held full size for about 5 and 18 s.
- **B did not re-shrink.** Its step needed pressure at 10 s, and warn had
  ended by then.
- **Warn could not be held.** `memory_pressure -l warn` ran for 90 s in
  A2, B and B2. The level still returned to normal about 6 s after warn
  began, when the box's shrink freed about 3.5 GiB. The re-shrink under
  sustained warn, where the host would compress the stranded pages first,
  was therefore not measured.
- **Relaxing deflates without changing the footprint.** 30 s after the
  host returned to normal, every arm relaxed to use plus 2048 MiB: the
  balloon fell to about 5698 MiB, and Tag 1 did not move. In A1 alone,
  Tag 1 then fell from 4119 to 3529 MiB between about 60 and 85 s after
  the shrink, at normal, with the balloon constant. Spike 2 saw such late
  drops; they remain unexplained.
- **Page cache alone is never returned (A0).** A first run wrote only
  the 4000 MiB to `/tmp`. Use stayed at about 500 MiB, so `high` never
  rose above use plus margin, and the controller set no target through
  150 s of warn. The footprint stayed at about 4.4 GiB. The same cache is
  ballooned away once a shrink fires for other reasons (A1 and the
  others), so this is a gap in the trigger: a footprint made of page
  cache is never returned on macOS.
- **A0 and A1 ran an earlier build of the patch.** It read N from an
  environment variable the box owner does not inherit, so N fell back to
  10 s under pressure only, as in B. In A1 warn had ended by then, and the
  guest's balloon held at 7171 MiB with no restore. Its `targets.log` was
  not written. Later arms read N from a file. The pressure step also
  differed: A0 idled 60 s at normal and then ran `memory_pressure` for
  120 s; A1 ran none, since the host was already at warn when the write
  ended. `balloon-trial.sh` is the final version.
- **PSI** `some avg10` was 0.00 in every sample of every arm.

`memory_pressure` ran for about 6.5 minutes in all: 120 s in A0 and
90 s in each of A2, B and B2.

## Recommendation

The residue is VZ's: it frees only ballooned pages the host has
compressed or swapped. What is known about closing it:

- A shrink at normal pressure finds the pages resident, as the cutover's
  shrink at warn onset did. So an idle-shrink trigger would strand them
  the same way.
- A restore and re-shrink at normal released nothing (B2).
- A restore and re-shrink after the host has compressed the stranded
  pages, under held warn, closed the gap in the gap probe's two cases. It
  is untested with the real controller: on this Mac warn did not hold
  once the box's shrink freed memory.

The remaining trial, for the operator: a smaller write that does not
trip warn, an idle period at normal, then `memory_pressure -l warn`
started from normal (A0 shows it holds warn then), a re-shrink 10 to
30 s after the inflate with the restore held at least 5 s, and the
compressed part of Tag 1 sampled (`footprint -v`).

Without that trial, the evidence supports a spec change rather than
controller work. The macOS Memory bullet would say that VZ frees only
ballooned pages the host has compressed or swapped, and that freed guest
memory still resident at the shrink stays in the box's footprint until
the host pages it out like any idle memory. It would also say that page
cache alone triggers no shrink. The 60 s reclaim criterion would be
dropped, and #525 closed.
