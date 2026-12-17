# CI e2e speedup (2026-12-17)

Recent `macOS e2e` CI runs on the self-hosted runner exceeded the 5-minute
budget in `AGENTS.md` (compile was ~3.7 s; `macOS check` finished in 3m24s
in parallel).

## Findings

1. **`share.rs` built `default` instead of `base`.**
   `a_share_reaches_only_its_folder_and_a_protected_path_is_refused` uses
   `TestEnv::own_cache("protected")` and only uses `BASE_IMAGE` and an empty
   `e2e-profile` inheriting `base` (`true`, `sh`, `perl`, `readlink`), yet
   ran `build --profile default`. Because `share` sorts last in `libtest`,
   it started after earlier tests finished and added ~181 s at the tail
   (10:35:57 to 10:38:58 in run `49775914140`).
2. **The runner cache cap wiped a single cold run.**
   `scripts/clean-mac-runner.sh` reset `pinfold-e2e-cache` above 2 GiB, and
   both `49773398919` and `49775914140` hit that limit. Logging `du -sk` in
   run `50044383002` measured a single cold run's cache at **9,794 MiB**
   (~9.6 GiB), so every CI run started cold and rebuilt `--profile default`
   in `base_image()`.

## Changes

- Switch `crates/e2e/tests/e2e/share.rs` from `build --profile default` to
  `build --profile base` (no guarantee assertions changed).
- Print `pinfold-e2e-cache` size in MiB in `scripts/clean-mac-runner.sh` and
  raise the reset cap from 2 GiB to 16 GiB so a normal cache survives
  between runs.

## Measurements (`macOS e2e`, self-hosted)

| Run | Condition | `share` test | Suite wall time | Job wall time | Cache after run |
|---|---|---|---|---|---|
| `49773398919` (before) | cold | ~184 s | 388.83 s | 6m47s | >2 GiB (reset) |
| `49775914140` (before) | cold | ~181 s | 390.63 s | 6m45s | >2 GiB (reset) |
| `50044383002` (after `share.rs` change) | cold | 60.5 s | 268.16 s | 4m42s | 9,794 MiB (reset at 8 GiB cap) |
