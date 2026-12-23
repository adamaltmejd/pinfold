---
name: code-cleanup
description: Audit pinfold's whole tree for yagni, duplication, wrong-altitude fixes and unmeasured cost, then land the deletions — directly, one commit per module, or as a written ticket when a change is a rework. Hands every control-touching or feature-removing finding to Adam as a spec question. Load this when asked for a cleanup, yagni, simplification or consolidation review of pinfold, before every minor or major release, where it is followed by the spec pass and the tag, and for a patch release's steps in section 5.
---

# /code-cleanup

AGENTS.md says the tree stays lean; this file is the recipe. Run it before
a minor or major release and whenever the tree feels fat. Preconditions:
main is green, no other runtime suite is using the image store, and the
operator has the sitting.

The pass reads the whole tree, not only a diff.

## 0. Measure

Take the numbers before anything moves, so the report can show what the
pass changed. Repeat at the end.

```sh
last=$(git describe --tags --abbrev=0)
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
- **Deferrals.** `rg -n -i 'TODO|FIXME|XXX|revisit' crates share`. A TODO is a violation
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
(docs/ARCHITECTURE.md, `docs/guarantees.md`, `docs/spec/*.md`, `profile/`). The test files are the
`test-audit` skill's: run its sweep in the same message and merge its
list into step 3.

Each prompt carries: the module's file paths; an instruction to read
`docs/ARCHITECTURE.md`, its relevant `docs/spec/*.md` file(s), and `AGENTS.md` first and the module's files whole; the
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
  (podman, Apple `container`, the kernel, git). Name the feature.
- `dup:` the same logic in two adapters, two modules, or an e2e helper
  copied into a test; one thing the spec states twice. Name the survivor.
- `shrink:` same logic, fewer lines, including a special case on a shared
  path that a general change to the mechanism removes. Show the form.
- `spec:` a cut that touches a control (the Always applied list, the proxy
  rules, the threat model's controls), removes a feature, or deletes
  a guarantee row. Not the agent's call; it goes to Adam.

Examples, invented to show the shape:

`core/runtime/apple.rs:L210: dup: image inspect parsed twice, once per adapter. Keep runtime/mod.rs::inspect. [spec: none] [-31]`

`pi/config.rs:L140: delete: retention.keep_failed read, set by no test and no spec line. Nothing replaces it. [spec: none] [-18]`

`core/proxy.rs:L402: spec: the literal-IP refusal also covers link-local v6. Cut would weaken proxy rule 3. [spec: L338] [-9]`

A speedup is a finding only with a before-number. The numbers that exist:
suite wall time per test file from the gate log, image build time, binary
size (`docs/archive/2026-09-24-injecting-routes-binary-size.md`).
Without one it is dropped, per AGENTS.md.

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
  one-module measured speedup with its numbers in `docs/archive/`. Group
  by module.
- **Adam's.** Every `spec:` finding, and anything an agent mistagged that
  touches a control, removes a feature, or deletes a guarantee row. These
  are spec changes. Put them in one list with the spec line each would
  change and the reason, and stop there until he answers. A yes lands as
  a spec file edit in the same commit as the deletion.
- **Rejected.** Everything else, each with the condition that would re-admit
  it. This list goes in the report; it is what stops the same finding
  returning next pass.

## 4. Land

Edit directly by default. The audit's context is in this session. One
commit per module, the message naming what was removed. Before each push:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test -p e2e --locked
```

The Mac suite runs here and on the self-hosted Mac runner in CI on the push.

Write a ticket instead when the change spans modules, is a multi-module
measured speedup, redesigns a module's internals rather than deleting
from them, or needs more than one sitting. Name the module(s), the
behavior at issue, and what the rework should remove, decouple or speed
up.

## 5. Report, and at a release

Repeat step 0. Write `docs/archive/YYYY-MM-DD-code-cleanup.md`: the numbers
table with before and after columns, the possible net from step 2 beside
the landed net, each commit or written ticket and what it removed, Adam's list
with his answers, and the rejected list with its conditions.

Before a minor or major release, the same file then carries the spec pass
from AGENTS.md. A patch release skips the cleanup and the spec pass,
writes no report, and starts at the next step.

Every release runs `scripts/bump-pins.py`, then `cargo update`: no scheduled
job moves the pins or the lockfile. The allow entries the script prints as newly
refused or no longer refused go under the notes' "Caller changes". Commit what
moved with the workspace version bump, tag `v<version>` and push the commit and tag
together (the release workflow runs the full CI suite on the tag before
publishing); the release workflow refuses a tag that does not match the
version.
