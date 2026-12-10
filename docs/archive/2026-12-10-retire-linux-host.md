# Retiring Linux host support

Date: 2026-12-10

## Decision

Retire Linux x64 host support (the Firecracker runtime, host VMM jail,
AppArmor profile helper, Linux release binary, Linux CI runner, and
guarantee Row 43). `pinfold` targets macOS 26+ on Apple silicon hosts
using Apple Virtualization.framework.

Linux ARM64 **guest** support remains unchanged: boxes and image builds
continue to boot the pinned `arm64` Linux guest kernel (`guest-kernel/`),
the embedded `aarch64-unknown-linux-musl` `pinfold-init` binary
(`crates/pinfold-init/`), and the `darwin-arm64` Linux guest builder root
(`builder-root/`).

## Rationale

- The sole operator runs `pinfold` on macOS Apple silicon; Linux host
  support was unused in practice.
- Maintaining the Firecracker backend added ~1,700 lines of dedicated
  runtime/jail/preparation code plus cross-platform branches across
  `core/`, `pi/`, `crates/e2e/`, artifact manifests, workflows, and
  `docs/ARCHITECTURE.md`, and forced workarounds specific to Firecracker
  (copying read-only folders into ext4 images at each start, no virtio-fs
  shares, host-side AppArmor/Landlock/userns jail management).
- A dedicated self-hosted Mac runner (`[self-hosted, macOS, ARM64, pinfold-nightly]`)
  now runs the full macOS e2e suite in CI, replacing the Ubuntu Firecracker
  CI runner while GitHub-hosted `macos-26` handles format and clippy checks
  for all pull requests (including external forks).
