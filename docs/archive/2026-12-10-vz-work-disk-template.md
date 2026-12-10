# macOS VZ build work-disk template and per-build builder-root verification

Date: 2026-12-10
Host: Apple Silicon macOS 26 (APFS), release build (`cargo build --release --locked --bin pinfold`)

## Motivation

Every macOS `pinfold image build` previously:

1. Spawned a VZ formatter VM to format a fresh 24 GiB empty `converter.ext4` on every uncached conversion (and `cache.ext4` on a cold cache).
2. Called `artifacts::builder()` inside every `formatter::format()` invocation as well as `Boot::prepare()`, re-hashing the 512 MiB `builder-root/root.ext4` multiple times inside a single build transaction: 4× for a warm `FROM scratch` build (`Boot::prepare`, build `input.ext4`, `convert/input.ext4`, `converter.ext4`), 5× on a cold cache or local-base build, and 6× on a cold local-base build.

## Change

- Added `formatter::work_image` on macOS, cloning a cached 24 GiB APFS `work-template.ext4` inside the builder cache directory (`~/.cache/pinfold/builder/<builder_identity>/work-template.ext4`) for `cache.ext4` and `converter.ext4`. The freshly formatted image is synced before cloning, template publication is best-effort via fixed staging rename + directory sync, and `work-template.ext4` is removed alongside `cache.ext4` when an `unclean` marker is present. Keying by builder identity matches `cache.ext4`: both are scratch filesystems whose ext4 options do not affect the converted root's bytes.
- Added `formatter::format_with` and `formatter::new_image_with`, passing the `Boot` artifacts verified once by `Boot::prepare()` into that transaction's formatter runs. Standalone formatter runs (new managed disks, `/tmp` template creation) still verify `builder-root/root.ext4` on each invocation.

## Before / after measurements

Isolated `XDG_STATE_HOME` / `XDG_CONFIG_HOME` / `XDG_CACHE_HOME` (with `~/.cache/pinfold/artifacts` symlinked), release binary signed with `scripts/sign.sh`:

| Scenario | Before | After | Delta |
|---|---|---|---|
| Cold-cache `FROM scratch` (creates `cache.ext4` + `converter.ext4`) | 6.920 s | 6.126 s | −0.794 s (−11.5%) |
| Warm-cache `FROM scratch` (3 runs, median; fresh `converter.ext4` each) | 5.963 s (`6.113, 5.963, 5.961`) | 4.944 s (`4.982, 4.944, 4.939`) | −1.019 s (−17.1%) |
| Local-base `FROM localhost/pinfold/image-bench-base:latest` (3 runs, median) | 6.405 s (`6.395, 6.405, 6.420`) | 5.384 s (`5.269, 5.485, 5.384`) | −1.021 s (−15.9%) |

On this host (`docs/archive/2026-12-10-root-hash-startup.md`), `ring` SHA-256 hashes ext4 images at ~0.37–0.47 s/GiB (~0.19–0.24 s per 512 MiB `builder-root/root.ext4` pass; `shasum -a 256` measured 0.97 s). Eliminating the `converter.ext4` formatter VM (~0.5–0.6 s of VM boot + `mkfs.ext4`) plus 3–4 redundant 512 MiB hashes (~0.6–0.9 s) accounts for the ~1.0 s (~16–17%) reduction per warm build.
