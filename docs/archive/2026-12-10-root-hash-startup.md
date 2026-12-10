# Skip `root.ext4` SHA-256 on `box up` (2026-12-10)

`catalog::root()` previously called `verify_root()`, streaming the entire
cached `root.ext4` (up to 8 GiB) through SHA-256 on every box start. The
completed root lives under the host user's `$XDG_CACHE_HOME/pinfold/images/`
and attaches read-only to boxes, so start-time hashing guarded only against
local storage corruption, a host attacker who already owns the cache, or a
bind mount exposing the cache inside a writable share (already outside the
threat model; and nothing in an image is security-relevant).

## Change

`catalog::root()` now calls `check_root()`, which checks via
`symlink_metadata` that the final path component is a regular file (not a
symlink) of the exact recorded `root_bytes` within `1..=ROOT_BYTES`. Full
SHA-256 verification (`verify_root()`) remains on publication
(`catalog::publish()`) and build reuse (`catalog::complete_root()`), and the
pinned builder root keeps its SHA-256 check on every use.

## Measurement

Measured on Apple silicon macOS only (`pinfold box up` wall time from spec
write to the `ready` JSON line, dev build using the existing
`[profile.dev.package.ring] opt-level = 3`, isolated `XDG_STATE_HOME`, 1
warmup run discarded followed by 3 timed runs; Linux/Firecracker was not
measured):

| Image | `root_bytes` | Before (median, runs) | After (median, runs) | Delta |
|---|---:|---|---|---:|
| `profile-base:latest` | 264 MiB | 0.749 s (0.793, 0.749, 0.739) | 0.668 s (0.668, 0.654, 0.689) | −0.081 s (−11%) |
| `profile-default:latest` | 1.30 GiB | 1.141 s (1.148, 1.141, 1.135) | 0.675 s (0.661, 0.702, 0.675) | −0.466 s (−41%) |
| local project agent image | 3.38 GiB | 1.907 s (1.925, 1.907, 1.876) | 0.668 s (0.668, 0.667, 0.677) | −1.239 s (−65%) |

Startup latency is now constant (~0.67 s) with respect to root image size.
The 13-test macOS e2e suite (`cargo test -p e2e --locked`) finished in
209.5 s (vs 234.7 s in the v0.18.0 cleanup report).
