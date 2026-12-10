# pinfold

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) is the spec, and it is binding.
`docs/archive/` is dated history, not a spec. This file holds the working
rules for changing the repository.

## Rules

- Implement the spec. A design change updates ARCHITECTURE.md in the same
  commit. Follow-up work is a written ticket, not a TODO in code.
- Living docs (README.md, ARCHITECTURE.md, this file) state the current
  contract only, tersely. Evidence, measurements and rationale go to a new
  dated file, `docs/archive/YYYY-MM-DD-topic.md`. Archive files are never
  updated to track the present.
- Build the smallest thing that meets the spec. No speculative abstractions,
  compatibility paths, or speedups that haven't been measured to matter.
  Delete rather than keep.
- The controls in ARCHITECTURE.md (Always applied, the proxy rules, the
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
  recorded in `docs/archive/`); an explicit product or UX feature
  (requested by the operator or named by the spec); or a consolidation
  or structural split that changes no test assertion and names what it
  removes or decouples (a concept, path, special case, duplicate, or
  tangled module boundary). Speculative abstractions and unmeasured
  speedups are rejected.
- Before each minor or major release, the `code-cleanup` skill with
  `test-audit`'s sweep: a whole-tree read for yagni, duplication, wrong-altitude fixes,
  unmeasured cost and assertion blocks under the bar, landed one commit
  per module, or recorded as a written ticket when a module needs rework; then the
  operator's spec pass over ARCHITECTURE.md and
  README.md (cut restatement and rationale, reconcile the guarantees
  table with the tests, close resolved open questions). The pass
  reports the release's delete/add ratio, the largest source file,
  ARCHITECTURE.md's line count and how many findings became written
  tickets, in a dated `docs/archive` file.
  Patch releases and nightly dependency and toolchain pin releases
  inherit that audit from the latest minor or major release. No unreleased
  implementation changes may accompany a nightly. A nightly requires the
  Linux x64 suite, the full Mac suite and all release
  builds. Action commit pins change only in
  reviewed manual updates.
- Every GitHub release's notes carry a "Caller changes" heading: each
  change to the box spec, a JSON line, an exit code or a CLI flag since
  the last release, or "None". A removal is a hard break named there.

## Tests

The suite is `crates/e2e`: one test per row of the Guarantees table in
ARCHITECTURE.md. It runs on Linux in CI for every pull request, push to
main and release tag, and on the Mac. Row 43 is tested on Linux only.

- **End-to-end only.** No unit tests, mocks, runtime stubs, or test-only code
  paths or flags in the binary. A test builds the real binary, starts real
  boxes, and observes from outside (exit codes, output, host files, the
  egress log) or acts from inside through `pinfold box exec`. The e2e crate
  never imports pinfold's internals; its only seams are a user's: the CLI,
  env vars, pinfold's host configuration, and the box spec.
- **A fixed list.** One test per guarantee in ARCHITECTURE.md, named for it
  (`box_has_no_route_to_host`, not `test_network_3`). A new test needs a new
  guarantee. A bug is a scenario its guarantee was missing: the fix extends
  that test and adds none. A critical bug no guarantee covers is a missing
  guarantee, so a spec change; any other bug is fixed without a test.
  Nothing tests argv shapes, file layout, help text or log wording; a
  reason is a spec-named token, and the prose around it is never asserted.
- **Critical behavior only.** A guarantee earns a row, and so a test, only
  when its break would be silent and costly: a weakened control, lost or
  exposed data, or a wrong result the user would trust. A break the user
  sees at once, as a crash or a clear error, gets no row; nor does
  convenience behavior. A missing refusal is silent, so a control (Always
  applied, the proxy rules, the threat model's controls) always keeps its
  row. The bar applies to rows; a row's positive control is part of its
  proof. The list stays small: a new row replaces or merges an old one
  where it can, and a row that no longer meets the bar is cut, with its
  test, as a spec change.
- **The hardest case.** A test's scenario is where the guarantee's mechanism
  is most likely to give: a race, a second run, a nested or reordered
  input. Not the first case that passes.
- **Expected values come from outside pinfold:** the spec, the runtime, the
  fixture, the host. Never from pinfold's own output or a copy of its logic,
  unless the guarantee is that two outputs agree.
- **Every assertion block earns its place:** a spec line, an observer
  outside the binary, an expected value from outside pinfold, and no twin
  elsewhere. One that fails the bar is deleted and the guarantee row edited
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
- **Linux TMPDIR:** the Linux suite runs with `TMPDIR` under the home and
  outside any Git checkout; row 43 needs it.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```
