# Pre-release code cleanup and test audit (v0.24.0, 2026-12-16)

Pre-release whole-tree cleanup, `test-audit` sweep, and spec pass ahead of `v0.24.0` (following `v0.23.0`).

## Numbers

| Metric | Before pass | After pass |
|---|---|---|
| Commits since `v0.23.0` | 4 | 7 |
| Diff since `v0.23.0` (all) | `+510 / -163` (0.32 delete/add) | `+517 / -220` (0.43 delete/add) |
| Diff since `v0.23.0` (`crates/`) | `+249 / -131` | `+249 / -168` |
| Total `.rs` lines | 37,069 | 37,032 (-37) |
| Largest source file | `core/box.rs` (1,362) | `core/box.rs` (1,362) |
| `docs/ARCHITECTURE.md` lines | 2,078 | 2,076 (-2) |
| Test lines (`crates/e2e`) / Binary lines (`crates/pinfold`) | 4,503 / 31,450 | 4,503 / 31,413 |
| Written tickets opened | — | 0 |
| Host e2e suite wall time | 7m43s (CI, 12/12) | verified on host + CI before tag |

- **Step 2 possible net:** `-112` lines across 5 read-only subagents (`-0` deps).
- **Landed net:** `-37` `.rs` lines, `-2` `ARCHITECTURE.md` lines, `-11` `builder-root/README.md` lines.

## Mechanical checks

- **Dependencies:** 14/14 normal crates in `cargo tree -p pinfold --depth 1 -e normal` match `docs/ARCHITECTURE.md` `## Code`.
- **Dead code:** `cargo clippy --all-targets --locked -- -W dead_code` reported 0 warnings.
- **Deferrals:** 0 `TODO`/`FIXME`/`XXX`; 3 valid revisit triggers (`core/proxy/dial.rs:318`, `core/proxy/rules.rs:173`, `core/login.rs:180`).
- **Trace tables:** 17/17 config keys documented; all CLI verbs and flags match `## CLI` and `### Process interface`; 12/12 guarantee rows match 1-to-1 to `#[test]` functions; no stale `.ext4`/`e2fsck`/`resize2fs`/`lost+found` references on managed Disks.

## Landed commits

1. `3070f52f` — `init/`: dropped `run_tool`'s retired `e2fsck` exit-code predicate and redundant `sync`, collapsed `AttachmentKind::Virtiofs`'s duplicate `mount_at` call, pointed `guest.rs`'s drifted `BOOT` layout comment at `init/wire.rs`, and dropped stale `init format` mention in `bootstrap.rs` (`-20` lines).
2. `9381df98` — `core/runtime/vz/`: inlined single-caller `formatter::new_image` into `tmp_image` and `Held::keep` into `Connector::dial` (`-17` lines).
3. `21dd9968` — `docs/ARCHITECTURE.md`, `builder-root/README.md`, `pi/config.rs`: merged duplicate `disk resize` text into `### Disk CLI`, replaced `builder-root/README.md` acquisition restatement with a pointer to `ARCHITECTURE.md#pinned-artifacts`, and fixed stale `; a disk never grows` template comment (`-13` lines).

## `test-audit` sweep

All 10 test files (12 guarantee rows: 1, 2, 5, 8, 11, 15, 26, 38, 44, 45, 47, 48) and `crates/e2e/src/lib.rs` were audited:
- Rows 1, 2, 5, 8, 11, 15, 26, 38, 44, 45, 47, 48: **Lean already.**

## Adam's spec questions

None — no control-weakening or feature-removing cuts were proposed.

## Rejected findings (with re-admission conditions)

- `init/export.rs` internal deduplications (`-47` lines): minor guest-init refactor with no bug; re-admit when `init/export.rs` protocol or streaming is next reworked.
- `pi/session/discovery.rs::live_box` (`-5` lines), `cli.rs::project_config` (`-3` lines), `core/image/preparation/job.rs::WORK_BYTES` (`-1` line): trivial micro-wrappers; re-admit when those files are next modified.
- Prior rejected findings in `docs/archive/2026-12-15-code-cleanup.md` remain unchanged.
