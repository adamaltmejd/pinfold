---
name: code-cleanup
description: Audit pinfold's whole tree, tests included, for yagni, duplication, wrong-altitude fixes and unmeasured cost, then land the deletions or write tickets; and judge any change that adds or edits an end-to-end test. Load this whenever a change touches a test, even a single one; when asked to audit, prune or review tests; when asked for a cleanup, yagni, simplification or consolidation review of pinfold; and before every release (a patch release needs only section 5).
---

# /code-cleanup

AGENTS.md says the tree stays lean; this file is the recipe. Run it before
a minor or major release and whenever the tree feels fat. Preconditions:
main is green, no other runtime suite is using the image store, and the
operator has the sitting.

The pass reads the whole tree, not only a diff. A change that only adds or
edits a test needs only section 6's questions.

## 0. Measure

Take the numbers before anything moves, so the report can show what the
pass changed. Repeat at the end.

```sh
last=$(git describe --tags --match 'v[0-9]*' --abbrev=0)
git log --oneline "$last"..HEAD | wc -l
git diff --shortstat "$last"..HEAD
git diff --shortstat "$last"..HEAD -- crates
wc -l $(git ls-files '*.rs') | sort -rn | head -5
wc -l -c docs/ARCHITECTURE.md docs/guarantees.md docs/spec/*.md
```

Count written tickets opened by this pass in its report. Record the suite's
wall time from the host run.

## 1. Mechanical checks

These answer without judgment. Run them first.

- **Dependencies.** `cargo tree -p pinfold --depth 1 -e normal` against the
  list under `## Code` in ARCHITECTURE.md. A crate in one and not the other
  is a finding.
- **Dead code.** `cargo clippy --all-targets --locked -- -W dead_code`.
  pinfold is a bin crate, so this catches unused `pub` items too. Every
  warning is a finding.
- **Trace tables.** Three, built with `rg`, kept in the scratchpad, by
  one subagent on the docs' tier (the work is lookup, not judgment): every key
  `pi/config.rs` reads, to its line under `## Configuration` (`docs/spec/projects.md`), to the test
  that sets it; every verb and flag `cli/` (`cli.rs` and `cli/*.rs`) parses, to its line under `## CLI` (`docs/spec/projects.md`) or its owning spec, to a test; every
  guarantee row in `docs/guarantees.md`, to its test. A row with a gap
  is a finding: code without a spec line is yagni, and a spec line without
  a test is either an untested guarantee or a line to cut.
- **Deferrals.** `rg -n -i 'TODO|FIXME|XXX|revisit' crates`. A TODO is a violation
  (follow-up work is a ticket). A revisit trigger that has fired, or one
  that names no trigger, is a finding.

## 2. Read, one agent per module, in parallel

Do not read the modules yourself. Launch one subagent per module through
the harness's subagent tool (in Claude Code, the Agent tool with the
`general-purpose` type; the Explore type locates code and does not audit
it), all in one message so they run concurrently, told to edit nothing.
Set the model on every call: a subagent that names none inherits the
session's. The code modules take the family's mid tier, the one below its
largest model (in Claude, Opus); the spec and the user-facing docs take
the tier below that (in Claude, Sonnet), never the smallest. Modules:
`cli/` (`cli.rs` and `cli/*.rs`), `core/box` and `core/plan/`,
`core/runtime` (including `vz/`), `core/proxy/`,
`core/clean` with `core/image` and `core/artifacts`, `dirs` and `init/`,
`pi/` (including `pi/config.rs` and `pi/session/`),
`crates/e2e/src/lib.rs`, and the spec
(docs/ARCHITECTURE.md, `docs/guarantees.md`, `docs/spec/*.md`, `profile/`). The test files get section 6's sweep in the same message; merge
its list into step 3.

Each prompt carries: the module's file paths; an instruction to read
`docs/ARCHITECTURE.md`, its relevant `docs/spec/*.md` file(s), `docs/rejected-cleanups.md` and `AGENTS.md` first and the module's files whole; the
step 1 findings that touch it; and the rest of this section verbatim,
from "The agent hunts" to the closing `Lean already.` The agent hunts
what the spec does not ask for, what the platform already does, and what
is said twice. Its best outcome is a shorter module.

One line per finding, no hedging:

`<file>:L<line>: <tag> <what to cut>. <replacement>. [spec: <line or none>] [-<N>]`

Tags:

- `delete:` dead code, an option nothing sets, a fallback for a state the
  spec says cannot occur, a comment restating the code. Replacement: nothing.
- `yagni:` a trait with one implementation, a helper with one caller, a
  layer that only delegates, a compatibility path. Inline it.
- `stdlib:` a hand-rolled thing `std`, `tokio` or `nix` ships. Name it.
- `native:` code doing what the runtime or the platform already does
  (Virtualization.framework, the kernel, git). Name the feature.
- `dup:` the same logic in two modules, or an e2e helper
  copied into a test; one thing the spec states twice. Name the survivor.
- `shrink:` same logic, fewer lines, including a special case on a shared
  path that a general change to the mechanism removes. Show the form.
- `spec:` a cut that touches a control (the Always applied list, the proxy
  rules, the threat model's controls), removes a feature, or deletes
  a guarantee row. Not the agent's call; it goes to Adam.

Examples, invented to show the shape:

`core/clean.rs:L210: dup: claim records parsed twice, here and in ownership.rs. Keep ownership.rs's. [spec: none] [-31]`

`pi/config.rs:L140: delete: retention.keep_failed read, set by no test and no spec line. Nothing replaces it. [spec: none] [-18]`

`core/proxy.rs:L402: spec: the literal-IP refusal also covers link-local v6. Cut would weaken proxy rule 3. [spec: L338] [-9]`

A speedup is a finding only with a before-number. The numbers that exist:
suite wall time per test file from the gate log, image build time, binary
size. Without one it is dropped, per AGENTS.md.

Out of scope: correctness bugs (a bug goes through the CLI and gets its
own ticket), test assertions, log and help wording (help is the
user-facing docs agent's, below). A test's positive control is never
bloat.

The agent ranks its list biggest cut first and ends with
`net: -<N> lines, -<M> deps possible.` Nothing to cut: `Lean already.`

**The user-facing docs.** In the same message, one more subagent reads
what a user reads: README.md, and the CLI's help from a build,
`pinfold --help` and `--help` after each verb (neither touches the
runtime or the state dir). The bar is AGENTS.md's for living docs, read
as a user who wants to use the tool: every sentence says how to use the
current tooling, as briefly as it can. It hunts history, motivation,
rationale, and references to tickets, bugs, issues or releases; a
sentence that restates the spec instead of pointing at it; wording longer
than its meaning; and drift, where help or README disagrees with the
spec's `## CLI` and Process interface blocks or with what the binary
does. Its prompt carries the finding line above with three tags, `cut:`,
`shrink:` (quoting the new text) and `drift:`, and it ends
`net: -<N> lines.` or `Lean already.` Error and log messages are not its
to judge. Its findings land with the docs; help text is the usage table
in `cli.rs`.

## 3. Judge

Merge the lists, dedup findings on the same mechanism, keep the ranking.
Then sort each into one of three piles.

- **Land it.** One module, no test assertion changes, and it names what
  it removes (a concept, a path, a special case, or a duplicate), or a
  one-module measured speedup with its numbers in the PR body. Group by
  module.
- **Adam's.** Every `spec:` finding, and anything an agent mistagged that
  touches a control, removes a feature, or deletes a guarantee row. These
  are spec changes. Put them in one list with the spec line each would
  change and the reason, and stop there until he answers. A yes lands as
  a spec file edit in the same commit as the deletion.
- **Rejected.** Everything else, each with the condition that would re-admit
  it, one line each in `docs/rejected-cleanups.md`; that file is what stops
  the same finding returning next pass. Delete its lines for code that is
  gone.

## 4. Land

Edit directly by default. The audit's context is in this session. One
commit per module, the message naming what was removed. Before each push:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test -p e2e --locked
```

CI runs the Mac suite again on the pull request.

Write a ticket instead when the change spans modules, is a multi-module
measured speedup, redesigns a module's internals rather than deleting
from them, or needs more than one sitting. Name the module(s), the
behavior at issue, and what the rework should remove, decouple or speed
up.

## 5. Report, and at a release

Repeat step 0. The PR body is the report: the numbers table with before and
after columns, the possible net from step 2 beside the landed net, each commit
or written ticket and what it removed, and Adam's list with his answers.

Before a minor or major release, the same body then carries the spec pass
from AGENTS.md. A patch release skips the cleanup and the spec pass,
writes no report, and starts at the next step.

Every release runs `scripts/bump-pins.py`, then `cargo update`: no scheduled
job moves the pins or the lockfile. The allow entries the script prints as newly
refused or no longer refused go under the notes' "Caller changes". Commit what
moved with the workspace version bump, tag `v<version>` and push the commit and tag
together (the release workflow runs the full CI suite on the tag before
publishing); the release workflow refuses a tag that does not match the
version.

## 6. Tests

AGENTS.md's Tests section is the bar. The unit is the assertion block,
because a test is a guarantee row.

**A change that adds or edits a test** answers five questions, from the diff
and the ticket. A missing answer sends it back.

1. Why the behavior is critical. If it is not, drop the test.
2. Which guarantee row.
3. Which change to the binary makes it fail, named in the test's comment.
   Review the named change; do not run it by hand.
4. Why the row's existing blocks do not already catch that failure, and
   whether this is the row's hardest case.
5. Which outside source gives each expected value.

**The sweep** is read-only first: subagents on the code modules' tier, each
with a few files of `crates/e2e/tests/e2e/` whole, AGENTS.md, the guarantees
table and `crates/e2e/src/lib.rs`. One line per block that fails the bar:

`<file>:L<a>-<b>: <tag> <what>. <delete|rewrite>. [row <N>]`

- `taut:` expected value from pinfold's own output or a copy of its logic.
- `easy:` the row's simplest case. Name the harder one.
- `unrelated:` a refusal that passes for another reason: a timeout, DNS, a
  different guard than the row names.
- `twin:` the same contract asserted in another block. Name the survivor.
- `detector:` wording, layout, or a count that is not the row.
- `promise:` the name or comment claims more than the scenario exercises.
- `seam:` a helper in `lib.rs`, or anything in the binary, that only this
  block needs.
- `minor:` the whole row fails Critical behavior only. A spec question for
  Adam.

`rewrite` is for a block that is the row's only proof of a contract. The
agent ends with `<N> blocks, <M> to delete.` or `Lean already.`

Delete a failing block and the helpers it orphans, one commit per test file.
A deletion that leaves a row without proof is Adam's, as a spec change. A
kept block that fails on main is a product bug: reproduce it through the CLI
and ticket it, never delete it. The report gives each disposition with its
row, and test lines beside binary lines.
