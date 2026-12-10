# macOS VZ `selected.ext4` coherence probe under `VZDiskImageCachingMode::Cached`

Date: 2026-12-10
Host: Apple Silicon macOS 26 (APFS), release build (`cargo build --release --locked --bin pinfold`)

All VZ disk attachments stay in `VZDiskImageCachingMode::Cached` (`docs/archive/2026-11-29-vz-disk-caching.md`). In `core/image/preparation/job.rs`, `selected.ext4` is created as a sparse zero file, attached read-only to the build VM, overwritten in place by the host (`populate()`) after discovery, and then flushed (`BLKFLSBUF`) and mounted by the guest.

## Probe

Built 3 consecutive pairs of images on top of `localhost/pinfold/profile-base:latest`:
1. Base image wrote a fresh nanosecond token to `/marker.txt`.
2. Child image built `FROM localhost/pinfold/image-probe-base-<i>:latest` with `RUN grep -qx <token> /marker.txt`.

## Result

3/3 passed (`probe-1-1796896514549931000`, `probe-2-1796896542249683000`, `probe-3-1796896590993199000`). No stale zero blocks or cached pages were observed.
