# VZ share retest: the stale window and shared Git

Date: 2026-12-01. Issue #281. Reruns the Apple `container` share probes
(`2026-11-11-apple-share-probe.md`, `2026-11-19-shared-git-probe.md`,
`2026-11-19-share-writable-git.md`) against a share made by pinfold's own
VZ runtime. Scripts and raw logs: `2026-12-01-vz-share-retest/`.

## Result

Nothing changed. The window, its length and every Git failure measured on
`container` 1.7.1 recur on VZ with pinfold's guest kernel:

- A host delete, rename, atomic replace or chmod is stale in the box for
  about one second after the box last looked at the path.
- A box commit within that window after a host commit drops the host's
  history from `main` (9 of 10 primed trials through plain `pinfold --`).
- Host `git status` with optional locks on, polling while the box
  commits, makes box commits record tracked files as deleted.
- Host commits concurrent with box commits lose commits, with
  `GIT_OPTIONAL_LOCKS=0` set on the host.
- New: a host command that only rewrites `.git/index` makes a box Git read
  wrong within the window. Box `git status` lists every tracked file as
  staged for deletion and untracked. The host was not damaged.

The "Not protected" text and the `git-optional-locks` warning still match
the measurements. No spec change follows.

## Environment

- macOS 27.2.1 (Darwin 27.2.0), arm64, 24 GiB.
- pinfold built from this branch's base, `1d5c1230` (0.10.2), debug, with
  toolchain 1.100.0 instead of the pinned 1.100.1, whose musl target is not
  installed on this Mac. Ad-hoc signed with `scripts/sign.sh`.
- Runtime: Virtualization.framework, guest kernel 6.18.57 aarch64. Share
  `virtiofs rw,nosuid,nodev,relatime` at the project's own path. Guest
  git 2.47.3, image `localhost/pinfold/profile-default:latest`.
- Host git 2.56.1.
- Private `XDG_CONFIG_HOME` and `XDG_STATE_HOME`, the user's image cache.
  The user's global Git configuration lives under `~/.config/git`, so the
  case 4 host observers ran without it; on 2026-11-19 they had it.
  starship's configuration comes from `STARSHIP_CONFIG` and was kept.
  A scratch project (not a Git repository) under the session scratchpad,
  default configuration (a share), kept with `pinfold start`.

`container-shim.sh` stands in for `container exec NAME ARGV…`: it runs
`pinfold -- ARGV` in the kept project box and rewrites `/work` to the
project path. The archived 2026-11 scripts ran unchanged through it, from
scratch copies; `run-a.sh` and `run-b.sh` hold the invocations.

**Join latency.** Each box step is a `pinfold -- CMD` session: 20 joins
of `true` took 0.15 to 0.47 s, median 0.37 s (`logs/join-latency.log`).
`container exec` took about 0.05 s. Every box step therefore lands about
0.4 s later than its nominal delay. The tables give nominal delays and,
where it matters, the time from the reference point to the end of the box
step.

## Stale window

`stale-timing.py`, 3 runs (`logs/timing-r*.log`). Each observation is one
join; "end" is when it returned.

| Nominal delay (s) | Observation ended (s) | Atomic replace, delete, rename, chmod |
|---|---|---|
| 0 | 0.45 to 0.46 | stale, 3 of 3 runs, all four operations, poll and quiet files |
| 0.5 | 0.94 to 0.98 | stale, 3 of 3 |
| 1 | 1.44 to 1.47 | correct, 3 of 3 |
| 2 to 120 | | correct |

1.7.1: stale at 0.5 s, correct at 1.0 s, first correct observation at
0.9 to 1.0 s. The resolution here is coarser: stale at up to 0.98 s,
correct from 1.0 s nominal. The replaced file read as missing, as on
1.7.1.

`git-heal.sh`, 3 reps, delays 0, 0, 0.5, 1, 2 s after a host commit
(`logs/git-heal.log`):

| Delay | `git log -1` | `git status` |
|---|---|---|
| first 0 | stale, "does not have any commits yet", 3 of 3 | `?? f` |
| second 0 | correct | ` M f` |
| 0.5 (ended at about 0.95 s) | correct | `D  f`, `?? f` (new; 1.7.1 showed ` M f` here) |
| 1, 2 | correct | clean |

## Case 1: host commit, then box commit

`c1.py`, 10 trials per delay; the 1.7.1 table had no 0.25 s row
(`logs/c1-*.jsonl`, `tally.py logs`). Loss is the host commit missing
from `main`.

| Variant | Delay (s) | History loss | Content loss | Box commit exit 0 |
|---|---|---|---|---|
| base | 0 | 10 | 10 | 10 |
| base | 0.25 | 10 | 10 | 10 |
| base | 0.5 | 0 | 4 | 10 |
| base | 1.0, 2.0 | 0 | 0 | 10 |
| status | 0 | 10 | 10 | 10 |
| status | 0.25 | 10 | 10 | 10 |
| status | 0.5 | 6 | 6 | 10 |
| status | 1.0, 2.0 | 0 | 0 | 10 |
| agent (status exec, then commit exec) | 0 | 5 | 5 | 9 |
| agent | 0.25 to 2.0 | 0 | 0 | 10 |
| waitvis (20) | 0 | 0 | 0 | 20 |
| waitvis1 (20) | 0 | 0 | 0 | 20 |

The box commit finishes about 0.4 s after its nominal delay, so "0.5"
here is near 0.9 s after the host commit. On 1.7.1 base lost history at
0 and 0.5 s and was clean from 1.0 s. The agent variant's two joins put
its commit at 0.26 to 0.84 s at delay 0 and later at the other delays,
which is why it lost less than on 1.7.1. Both wait variants kept the host
commit in all 40 trials, as on 1.7.1.

## Case 4: host observer, box commits

`c4.py MODE 3 30` (`logs/c4-*.jsonl`).

| Mode | Anomalous | Refusals | Commits landed | Final tree on `main` | 1.7.1 anomalous |
|---|---|---|---|---|---|
| none | 0/90 | 0 | 90/90 | `a b mine` (3/3) | 0/90 |
| hostpoll | 87/90 | 1 | 89/90 | `mine` (3/3) | 85/90 |
| starship | 0/90 | 0 | 90/90 | `a b mine` (3/3) | 0/90 |
| nolocks | 0/90 | 0 | 90/90 | `a b mine` (3/3) | 0/90 |
| ol0 | 0/90 | 0 | 90/90 | `a b mine` (3/3) | 0/90 |
| status1 | 72/90 | 0 | 90/90 | `mine` (3/3) | 84/90 |
| status5 | 60/90 | 0 | 90/90 | `mine` (3/3) | 63/90 |
| log | 0/90 | 0 | 90/90 | `a b mine` (3/3) | 0/90 |
| diffstat | 87/90 | 3 | 87/90 | `mine` (3/3) | 86/90 |
| guestloop | 5/90 | 3 | 87/90 | `a b mine` (3/3) | 5/90 |
| guestpoll | 6/90 | 4 | 86/90 | `a b mine` (3/3) | 6/90 |

`fsck` exited 0 in every repository. Each box iteration is about 0.4 s
slower than under `container exec`, so a host observer runs more often per
box commit than on 1.7.1.

## Host add and commit against a committing box

`hc.py 3 30`, host with `GIT_OPTIONAL_LOCKS=0` (`logs/hc.jsonl`,
`hcsum.py`).

| Repo | Host anomalous | Host refusals | Host commits exit 0 | Host on `main` | Box commits exit 0 | Box on `main` | Commits on `main` | Final tree |
|---|---|---|---|---|---|---|---|---|
| 1 | 28/30 | 0 | 30 | 3 | 12 | 1 | 4 | `theirs` |
| 2 | 29/30 | 3 | 27 | 4 | 16 | 1 | 5 | `mine theirs` |
| 3 | 28/30 | 8 | 22 | 0 | 11 | 1 | 1 | `theirs` |

Refusals were `index.lock: File exists` and one `cannot lock ref 'HEAD'`.
`main` kept one root; `a` and `b` were gone from it and untracked on the
host; `fsck` exited 0. 1.7.1 showed the same shape.

## New: a host command that only rewrites the index

`run-c.sh`, a second scratch project whose root is the repository, so the
box uses pinfold's own `safe.directory` and no probe environment. Per
trial: host `touch a`, 1.1 s so the entry is not racily clean, a box
prime (`git status; git log -1`), then host `git status --porcelain`
(optional locks on). The index got a new inode in 40 of 40 trials. After
the delay, one join ran `git status --porcelain`, `git diff --cached
--name-status` and `git log -1` (`logs/index-only.log`).

| Delay (s) | Join ended (s) | Box `git status` | Box `git diff --cached` | Host afterwards |
|---|---|---|---|---|
| 0 | 0.44 to 0.49 | `D a`, `D b`, `?? a`, `?? b`, 10 of 10 | `D a`, `D b`, 10 of 10 | clean, nothing staged, `fsck` 0 |
| 0.5 | 0.94 to 0.98 | the same, 10 of 10 | `D a`, `D b`, 9 of 10; empty, 1 | clean |
| 1, 2 | 1.44 to 2.52 | clean | empty | clean |

`git log -1` was correct throughout. The box reads the index as empty for
about one second after a host rewrite. A box command that commits in that
state records the files as deleted, as case 4 shows; a read alone did not
damage the host.

A first run with the box prime before the 1.1 s sleep, so the host rewrite
landed after the window had expired, was clean in 40 of 40
(`logs/index-only-prime-early.log`). It shows that the window counts from
the box's last lookup.

## The guest commit that once lost history

The 2026-11-11 first probe, repeated through plain `pinfold --` in the
same project: host commit, then at once one join of
`echo g >> g; git add g; git commit` (`logs/guest-commit-repeat.log`).
The commit join ended 0.28 to 0.55 s after the host commit, and once 2.8 s.

| Mode | History kept | Result when lost |
|---|---|---|
| primed: a box `git status; git log -1` join just before the host commit | 1 of 10 | `main` a parentless `guest` commit with tree `g`; `a` and `b` untracked; exit 0; `fsck` 0 |
| unprimed: no box lookup in the second before | 10 of 10 | |

The history loss reproduced in 9 of 10 trials where the box had looked
at the repository within the second before the host commit, which an
agent's own `git status` does.

## Not tested

- Editors and GUI Git clients; several boxes on one share; long runs.
- Effective delays below about 0.3 s: a join cannot start sooner.
- Linux: shares are unsupported there.
