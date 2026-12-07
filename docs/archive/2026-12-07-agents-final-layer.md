# Agents as a final layer, measured, 2026-12-07

Ticket #560. The question is whether a pinfold-owned final layer that
installs the agents on the launched image would make an agent update
cheaper than today's layout, where `default` installs them and every
image above `default` rebuilds when an agent version changes.

## Result

On a copy of RRT's recipe chain (`default` → RRT's profile → RRT's
project), with a release build of 0.14.0 on an M-series Mac (10 cores,
macOS 27.2):

| | Today: agents in `default` | Prototype: agents last |
|---|---|---|
| Rebuild after a Claude version change, clean runs | 509.8 s, 478.3 s | 206.6 s, 135.9 s, 108.5 s |
| Same, other host work seen at the run's end | 474.5 s | 123.0 s |
| Rebuild with no version change (floor) | 26.9 s | 26.7 s |
| Images rebuilt per agent change | 3 of 3 | 1 of 3 (the project's) |
| New layers per agent change (distinct, compressed) | 19 layers, 1133 MiB | 2 layers, 416–426 MiB |
| Same, stored in the image store | 33 blobs in three images (416 + 516 + 1133 MiB) | 2 blobs in one image |
| Image store, steady state | 8.4 GiB | 5.6 GiB |
| Builder cache allocated, growth per change | +3.9, +4.1, +0.8 GiB | +2.8, +1.4, +2.6, +1.0 GiB |

An agent update takes about 8 minutes today (478–510 s) and 109–207 s
with agents last (median 136 s): about 5.5–6 minutes saved per rebuild of
this project.

Stage times (seconds, from timestamped stderr):

| Run | `default` | profile | project |
|---|---|---|---|
| today bump 1 | 101 | 62 | 347 |
| today bump 2 | 69 | 61 | 348 |
| today bump 3 (disturbed) | 78 | 64 | 332 |
| prototype bump 1 (disturbed) | 4 | 4 | 114 |
| prototype bump 2 | 5 | 8 | 194 |
| prototype bump 3 | 5 | 8 | 122 |
| prototype bump 4 | 5 | 4 | 99 |

In the prototype the project stage holds the agent download and install
(the same ~420 MiB both layouts fetch) and the export and root
derivation of the project image (3.4 GiB root), which every layout pays
for the launched image; the split between them was not measured. Today the project stage also reruns every RRT
step (apt with R and Chromium, the arrow build from CRAN, Node), and the
profile stage reruns its steps.

## Observations

- Builder cache: about 4 GiB more allocated per change today, 1.4–2.8
  GiB with agents last, both from the OCI export the cache disk also
  holds and the new layers. The size is the sparse disk's allocated
  blocks, a high-water mark. BuildKit trims the cache to 8 GiB when the
  builder starts, so growth should stop; the last run of each layout
  grew less (+0.8, +1.0 GiB at 15–16 GiB), which suggests that, but one
  run each does not show a plateau.
- The image store stays flat in both layouts: retention keeps only the
  newest build of each family. The prototype's store is 2.8 GiB smaller
  because `default` and the profile no longer carry the agents (roots of
  0.26 and 0.51 GiB instead of 1.27 and 1.52 GiB).
- Today an agent update also reruns RRT's unpinned steps (`apt-get
  install`, `install.packages("arrow")`, rustup-init). 19 of the
  project's 24 layers got new digests on every change. The toolchain can
  therefore move whenever an agent moves. Whether content changed was
  not checked.
- The prototype's first cold project build, with the agent stages added
  to the RRT recipe, failed with `resource: builder job deadline` 301 s
  into the project stage. The build job (BuildKit and the OCI export) has
  300 s (`JOB_TIME`); root conversion is a separate job with its own
  300 s. Cold RRT steps plus the agent install exceed it. With the RRT
  layers already cached the same recipe built. Today's RRT project stage
  (330–350 s on a change) passes because the conversion is outside the
  build job, but the build job alone was not timed.
- Root derivation happens in the build (the ext4 root is in the store
  when `build` returns), so the timings include it and a launch after
  either layout pays no further conversion.

## Method

- Binary: `cargo build --release` of main at 09c193cc (0.14.0), signed
  with `scripts/sign.sh`, run from the worktree's `target/`.
- Two separate sets of `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and
  `XDG_CACHE_HOME`, one per layout, each with its own builder cache and
  image store, as `crates/e2e` sets them. Nothing was shared with the
  host's own pinfold roots.
- Recipes: a user `default` copied from `profile/default`; a profile
  `rrt` with the `adam-local` Containerfile and `share/`; a project
  (a fresh Git checkout under `target/`) with `profile = "rrt"`, a disk
  mount, and RRT's project Containerfile. No routes or credentials.
- Every agent was pinned so that only Claude moved: pi `v1.8.0` and
  Codex `rust-v0.174.0` replaced their latest-release lookups, and
  Claude's `stable` lookup became a literal version. A change writes the
  next literal into the resolver stage, as a new upstream release would
  change the resolver's output. Versions 2.1.328 (cold, no change),
  then 2.1.329, 2.1.330, 2.1.331 and 2.1.332 in that order.
- Today's layout: the recipes as they are.
- Prototype: `default` ends after its base steps and keeps its `ENV`
  line; the resolver and install stages move unchanged to the end of
  the project recipe, built `FROM localhost/pinfold/profile-default`,
  and a final stage `FROM` the project's own image copies
  `/opt/pinfold/agents`, makes the four `PATH` links and sets the agent
  `ENV`. Its cold build was staged (RRT recipe first, then with agents)
  because of the job deadline above.
- Each run: wall time of `pinfold build` (`python3 time.time()`), stderr
  timestamped per line, `du -sk` of the builder directory and image store
  before and after, and each `:latest` image's layer digests from the
  store's OCI manifests. The installed version was read from
  `/opt/pinfold/agents/install.txt` in each new layer; every bump
  installed the intended Claude version, and in the prototype the
  `default` and profile images kept their ids.
- Runs started only when `ps` showed no `run-mac-e2e` and no other
  `pinfold … build`. The same check ran again when a run ended; a run
  that found other work then is marked as such and not counted as clean
  (one was another session's `clippy`, caught because its argv matched).
  The check samples only the start and end, so work that came and went
  mid-run is not excluded; it may explain the 206.6 s prototype run.
- Order: today's cold, no-change, bump 1 and bump 2; then the
  prototype's cold, no-change and bumps 1–3; then today's bump 3 and the
  prototype's bump 4. 2.1.332 was used by the prototype only.

## Recommendation

The difference matters in practice. Claude ships almost daily and every
managed build re-resolves agents, so on RRT nearly every rebuild pays
about six extra minutes and rewrites three images instead of one. It also
reruns the project's unpinned toolchain steps whenever an agent moves.
The proposed spec change: managed builds install the agents in a stage
that pinfold appends to the launched managed image (the project's, or the
profile's when the project has no recipe). The resolver and install
stages build from `default`'s image, so their cache is shared across
profiles and projects. Appended to the project recipe, as prototyped,
they share its 300 s build job, which a cold RRT build exceeded; as a
separate final build they would add one more export and root
derivation, which was not measured. The spec change must choose. `default` and profile recipes stop installing
agents, and the rule that a recipe not built on `default` keeps the
resolver stage is replaced. Explicit and caller images are unchanged.
The parts that need Adam's decision are a profile with no recipe, which
now needs an image of its own or a final stage at the project, and
whether a user `default` may still own its agent installation.
