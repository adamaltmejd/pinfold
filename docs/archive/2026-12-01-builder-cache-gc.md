# Builder cache garbage collection (#558)

BuildKit ran with `--oci-worker-gc=false` from the October trial scripts
into 0889804d. No archive file records a reason. The trial measured
caches, which may be why. With GC off the cache only grew, and builds
failed with ENOSPC after about ten rebuilds of a five-profile chain.

The builder now passes `--oci-worker-gc-keepstorage=8589`. In BuildKit
0.34.1 that flag sets the reserved space in decimal megabytes. GC runs
about a second after the daemon starts and a second after each solve,
then waits a minute. The daemon stops right after its build, so in
practice GC runs at start.

## Measurement, Mac, 2026-12-01

These were isolated XDG dirs with a fresh cache. Seven
`pinfold build --profile adam --no-cache` runs (default → documents →
adam), then one cached `default` build. Host-allocated size of
`cache.ext4` after each:

| Build | Seconds | Host size |
|---|---|---|
| 1 | 277 | 3.57 GiB |
| 2 | 229 | 5.51 GiB |
| 3 | 253 | 7.87 GiB |
| 4 | 251 | 9.71 GiB |
| 5 | 302 | 11.32 GiB |
| 6 | 267 | 12.90 GiB |
| 7 | 233 | 13.36 GiB |
| cached default | 14 | 13.36 GiB |

The host size is a high-water mark. The stop's FITRIM skips free
extents under 1 MiB, so it overstates use. A throwaway init that printed
`df /work` and `buildctl du` after the cached build showed 8,756,308 KiB
used on `/work` and a BuildKit total of 8.43 GB. That is under the
8.59 GB bound, after seven builds of about 1.6 to 3.6 GiB each.
