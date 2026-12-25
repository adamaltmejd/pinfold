# pinfold

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
[docs/guarantees.md](docs/guarantees.md), and `docs/spec/*.md` are the spec, and
they are binding. This file holds the working rules for changing the
repository. Reports and evidence up to 2026-12-23 are in the tag
`docs-archive-2026-12-23` (`git show docs-archive-2026-12-23:docs/archive/`);
they are not a spec.

## Rules

- Implement the spec. A design change updates the relevant spec file in the
  same commit. Follow-up work is a written ticket, not a TODO in code.
- Living docs (README.md, the spec files, this file) state the current
  contract tersely, along with brief motivation for design decisions and
  controls. New measurements and evidence go in the PR body, not in a file.
- Build the smallest thing that meets the spec. No speculative abstractions,
  compatibility paths, or speedups that haven't been measured to matter.
  Delete rather than keep.
- The controls in the spec (Always applied, the proxy rules, the
  threat model's controls) are exact. Weakening one is a spec change, never an
  implementation detail.
- Security lives in the pinfold binary. Nothing in an image, the profile or
  a pi extension is security-relevant.
- No secret value in argv, logs, or any file pinfold writes.
- Dependencies are the ones ARCHITECTURE.md lists. A new one needs a reason
  in its commit message.
- Plain prose, short sentences, in docs and comments. Comment only
  non-obvious intent, footguns, issue links and revisit triggers.
- A ticket is admitted for: a new guarantee; a bug reproduced through
  the CLI; a speedup measured to matter (with before-and-after numbers
  in the PR body); an explicit product or UX feature
  (requested by the operator or named by the spec); or a consolidation
  or structural split that changes no test assertion and names what it
  removes or decouples (a concept, path, special case, duplicate, or
  tangled module boundary). Speculative abstractions and unmeasured
  speedups are rejected.
- The whole-tree audit (the `code-cleanup` skill) runs when the operator asks
  or after a large change, not before each release.
- Action commit pins change only in reviewed manual updates.
- A kernel pin's review compares `guest-kernel/build.sh` at its release's target
  commit with the pull request's.

## Releases

1. Read the changes since the last release, code and spec.
2. Run `scripts/bump-pins.py` and `cargo update`, and ship what they move with
   the version bump. No scheduled job does.
3. Merge that pull request with CI green, then push an annotated tag
   `v<version>` on the merge commit. Its message becomes the release notes:
   `git tag -a v<version> --cleanup=verbatim -F <notes>`. Without that flag git
   drops the `##` headings, and a pushed `v*` tag cannot be moved.

Every GitHub release's notes carry a "Caller changes" heading: each change to
the box spec, a JSON line, an exit code or a CLI flag since the last release,
and each allow entry `bump-pins.py` prints, or "None". A removal is a hard
break named there. A pinfold release's notes also carry one line with the
source (`git ls-files 'crates/*.rs' | xargs cat | wc -l`) and spec
(`cat docs/ARCHITECTURE.md docs/guarantees.md docs/spec/*.md | wc -l`) line
counts beside the last release's.

## Tests

The suite is `crates/e2e`: one test per guarantee in `docs/guarantees.md`.
It runs on the self-hosted Mac runner in CI for every same-repo pull request
and release tag.

- **End-to-end only.** No unit tests, mocks, runtime stubs, or test-only code
  paths or flags in the binary. A test builds the real binary, starts real
  boxes, and observes from outside (exit codes, output, host files, the
  egress log) or acts from inside through `pinfold box exec`. The e2e crate
  never imports pinfold's internals; its only seams are a user's: the CLI,
  env vars, pinfold's host configuration, and the box spec.
- **A fixed list.** One test per guarantee in `docs/guarantees.md`, named for it
  (`box_has_no_network_but_loopback`, not `test_network_3`). A new test needs a new
  guarantee. A bug is a scenario its guarantee was missing: the fix extends
  that test and adds none. A critical bug no guarantee covers is a missing
  guarantee, so a spec change; any other bug is fixed without a test.
  Nothing tests argv shapes, file layout, help text or log wording; a
  reason is a spec-named token, and the prose around it is never asserted.
- **Critical behavior only.** A guarantee earns its place, and so a test, only
  when its break would be silent and costly: a weakened control, lost or
  exposed data, or a wrong result the user would trust. A break the user
  sees at once, as a crash or a clear error, gets no guarantee; nor
  does
  convenience behavior. A missing refusal is silent, so a control (Always
  applied, the proxy rules, the threat model's controls) always keeps its
  guarantee. The bar applies to guarantees; a guarantee's positive control is
  part of its proof. The list stays small: a new guarantee replaces or merges
  an old one where it can, and one that no longer meets the bar is cut, with its
  test, as a spec change.
- **The hardest case.** A test's scenario is where the guarantee's mechanism
  is most likely to give: a race, a second run, a nested or reordered
  input. Not the first case that passes.
- **Expected values come from outside pinfold:** the spec, the runtime, the
  fixture, the host. Never from pinfold's own output or a copy of its logic,
  unless the guarantee is that two outputs agree.
- **Every assertion block earns its place:** a spec line, an observer
  outside the binary, an expected value from outside pinfold, and no twin
  elsewhere. One that fails the bar is deleted and the guarantee edited
  to match; rewriting is the exception.
- **Tests must be able to fail:**
  1. Positive controls. Every "refused" test shows the allowed version
     succeeding in the same box. Where the refusal comes from the box's
     or build's own configuration, or before any box exists, it succeeds
     in a second one in the same project that differs only in that
     setting.
  2. Assert the reason, not only the failure: a proxy 403 plus the log entry
     naming why. A timeout or DNS error is not a pass.
  3. Names its sabotage: the change to the binary that makes it fail, in
     the test's comment. Nothing reruns it on an edit that changes no
     assertion.
- **Deterministic.** No sleeps: wait on pinfold's readiness signals. No
  retries: a flaky test is a bug to fix or delete. Fixtures run on the host
  (an HTTP service behind a route, a fake OpenAI-compatible model). The only
  public endpoints are `api.github.com` (allowed) and `example.com`
  (denied to boxes, and reachable from builds as guarantee 44's control).
- **Budget:** the suite runs in under 5 minutes in CI.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```
