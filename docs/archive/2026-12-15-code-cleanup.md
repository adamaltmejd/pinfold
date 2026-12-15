# Pre-release code cleanup and test audit (v0.23.0, 2026-12-15)

Pre-release whole-tree cleanup, `test-audit` sweep, and spec pass ahead of `v0.23.0` (following `v0.22.3`).

## Numbers

| Metric | Before pass | After pass |
|---|---|---|
| Commits since `v0.22.3` | 5 | 13 |
| Diff since `v0.22.3` (all) | `+2649 / -4719` (1.78 delete/add) | `+2709 / -5008` (1.85 delete/add) |
| Diff since `v0.22.3` (`crates/`) | `+2334 / -4205` | `+2372 / -4450` |
| Total `.rs` lines | 37,158 | 36,951 (-207) |
| Largest source file | `core/box.rs` (1,372) | `core/box.rs` (1,362) |
| `docs/ARCHITECTURE.md` lines | 2,091 | 2,081 (-10) |
| Test lines (`crates/e2e`) / Binary lines (`crates/pinfold`) | 4,510 / 31,469 | 4,503 / 31,269 |
| Written tickets opened | — | 0 |
| Host e2e suite wall time | 3m38s (12/12) | verified in CI before tag |

- **Step 2 possible net:** ~`-644` lines across 13 read-only subagents (`-0` deps).
- **Landed net:** `-207` `.rs` lines, `-10` `ARCHITECTURE.md` lines, `-12` `README.md` lines.

## Mechanical checks

- **Dependencies:** 14/14 normal crates in `cargo tree -p pinfold --depth 1 -e normal` match `docs/ARCHITECTURE.md` `## Code`.
- **Dead code:** `cargo clippy --all-targets --locked -- -W dead_code` reported 0 warnings.
- **Deferrals:** 0 `TODO`/`FIXME`/`XXX`; 2 valid revisit triggers (`core/proxy/rules.rs:173`, `core/proxy/dial.rs:318`, both tied to `ring` TLS crypto).
- **Trace tables:** 17/17 config keys documented; 12/12 guarantee rows matched 1-to-1 to `#[test]` functions; added `--project` long flag to `ARCHITECTURE.md` Terms.

## Landed commits

1. `87f1c788` — `core/process.rs`, `core/mounts.rs`, `core/box.rs`, `pi/config.rs`: removed unreachable `output_cancellable`, `STDERR_KEPT`, `pump`, and `feed` (leftover from retired Git crossing); removed always-`true` `bidirectional` parameter from `check_paths_outside`; collapsed duplicate `HOME` component check (`-143` lines).
2. `d9c747bd` — `core/runtime/sockets.rs`: removed legacy `v/` vsock-subdirectory recovery path and replaced `unsafe` raw-fd casts with `OwnedFd::from(socket).into()` (`-22` lines).
3. `614ad307` — `core/proxy.rs`: combined `scope_removals` and `remove` into one `Vec` (`-3` lines).
4. `d9b2fa7b` — `core/image/preparation/catalog.rs`: derived `Clone` on `Image` (`-12` lines).
5. `2e10d611` — `pi/`: unified `select_project`/`optional_project`, shared optional single-name arg parser for `start`/`stop`, simplified `project_status`, and wrote `Admitted`/`Kept` before inserting into `leases`.
6. `048c159f` — `cli/` + `update.rs`: extracted `print_projects_table` and `ready_lock`, shrank `parse_project_remote`, removed stale Git remote helper doc comment, updated `pinfold --help` (`-24` lines).
7. `cb65fb86` — `crates/e2e/src/lib.rs`: inlined single-caller `Roots::apply` and dropped retired `!name.starts_with("GIT_")` exemption (`-7` lines).
8. `677e94ea` — `docs/ARCHITECTURE.md`, `README.md`: spec and living-doc pass — removed stale nested `.git` discovery and `Git helpers` wording, fixed `_Avoid_: workspace`, reconciled `README.md` examples (`-p NAME`, `NAME:`, `clean --idle AGE (NAME|--all-projects)`, `/work/<name>` + `pinfold cp`), trimmed restatement (`-22` lines).

## `test-audit` sweep

All 10 test files (12 guarantee rows: 1, 2, 5, 8, 11, 15, 26, 38, 44, 45, 47, 48) were audited:
- Rows 1, 2, 5, 8, 11, 15, 38, 44, 45, 47, 48: **Lean already.**
- Row 26 (`credentials.rs:L725-743`, flagged `twin:`): **Rejected** — this block is the only check sending forged `X-Goog-Api-Key` and `Authorization` headers to the Google Pi login route while preserving `?alt=sse`, which Row 26 explicitly requires.

## Adam's spec questions

None — no control-weakening or feature-removing cuts were proposed.

## Rejected findings (with re-admission conditions)

- `catalog.rs:L219` (`Source` / `Image.sources` write-only in `catalog.json`): kept as specified at `ARCHITECTURE.md:L1342` for build provenance. Re-admit if `catalog.json` schema is intentionally simplified in a spec change.
- `job.rs:L107` (`Inputs::local_resolutions` round-trip): multi-place refactor of image preparation; re-admit in a dedicated cleanup ticket if `job.rs` is touched again.
- `core/cp.rs` vs `core/disk_export.rs` async/sync file receive consolidation: `cp.rs` is async tokio streaming while `disk_export.rs` is synchronous; re-admit only if both converge on one runtime model.
- `core/ownership.rs:L61` (`nix::fcntl::Flock` -> `std::fs::File::lock`) and `stop_reply`: touches lock/ownership primitives across modules; re-admit in a dedicated ownership refactor.
- `init/pid1.rs:L161` (`PINFOLD_BOX_ENV_` hex encoding): kept as defensive boundary encoding across `execve`; re-admit only if measured to matter.
- `init/export.rs` / `init/session_io.rs` internal deduplications: minor (`-40` lines) in guest init; re-admit when guest init is next modified.
- `pi/session_snapshot.rs:L18` (`Bytes` hex wrapper -> `Vec<u8>`): JSON arrays of integers would bloat admission frames and hurt debuggability; re-admit if admission wire switches to binary framing.
- `pi/session/control.rs:L343` (`write_diagnostics` async rewrite) and `pi/session/owner.rs:L452` (`ControlPlane` select-arm extraction): non-trivial async supervision refactors; re-admit if owner supervision is reworked.
- `core/proxy/http.rs:L483` (`read_head` -> `read_line_capped` loop): subtle head-cap boundary in proxy parser; re-admit with dedicated proxy framing tests.
- `crates/e2e/src/lib.rs:L844` (`Leftover` accessors): minor (`-10` lines) harness helper; re-admit when `owner.rs` is next modified.
