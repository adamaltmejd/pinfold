# Reuse unchanged managed build stages and split agent install layers (2026-12-12)

Measured on `v0.22.0` (`8d4add89`, 3 bundled agents) vs candidate (4 bundled
agents, adding `agy`, with per-agent BuildKit stages and normalized mtimes in
`profile/default/agents/Containerfile`, and `pinfold build` reusing unchanged
`base`, profile and project stages when `--no-cache` is omitted). Both runs
used isolated XDG roots on APFS with a 4-stage project (`base` -> `default` ->
project stage adding a 256 MiB layer -> `agents`).

## Measurements

| | Before (`v0.22.0`, 3 agents) | After (4 agents incl. `agy`) | Delta |
|---|---|---|---|
| Cold 4-stage `pinfold build` wall time | 135.80 s | 172.96 s | +37.16 s (adds `agy` download + extract) |
| Warm incremental `pinfold build` (run 1) | 23.34 s | 14.66 s | -8.68 s (-37.2%) |
| Warm incremental `pinfold build` (run 2) | 23.22 s | 12.20 s | -11.02 s (-47.5%) |
| Builder VMs booted on warm `pinfold build` | 4 (`base`, `default`, `project`, `agents`) | 1 (`agents` only) | -3 builder VMs |

## Verification

- Booted the built candidate project image and verified `claude --version`
  (`2.1.332`), `pi --version` (`1.10.0`), `codex --version` (`0.177.3`), and
  `agy --version` (`1.5.30`).
- On `registry-research-toolkit` (~5 GiB root image, `adam-local` profile with
  10 auto-resolved agents and tools), decoupling the `agents` assembly stage
  from `agent-resolve` and staging binaries under `/out/bin` preserved the OCI
  manifest digest when no upstream version changed, skipping `Phase::Convert`
  and dropping incremental `pinfold build` from `268.84 s` to `121.65 s` /
  `126.71 s` (vs `609 s` cold 4-stage build).
- `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`,
  `cargo clippy --package pinfold-init --target aarch64-unknown-linux-musl --locked -- -D warnings`,
  and `cargo test -p e2e --locked` (13/13 passed in 247.10 s) passed on Apple
  silicon macOS.
