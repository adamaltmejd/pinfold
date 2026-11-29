# VZ disk caching and guest memory corruption

2026-11-29. Pre-implementation check 8 of the VZ move (#515). Raw logs:
`~/code/pinfold-runtime-study-2026-11-27/check8/` and `vzcorrupt/`.

## Finding

In check 8's six runs, every prototype VZ guest that ran the registry-research-toolkit release
catalog build (`reg-build build --release`) corrupted its own memory
within 54–282 s. The faults were kernel oopses, `BUG: Bad rss-counter`,
slab freelist corruption and a `reg-build` segfault. That held with no
balloon device, with THP off, at 4 and 8 vCPU, at 14 and 20 GiB, and on
both pinfold's 6.18.57 kernel and Apple's 6.18.15.

The prototype attached its disks with
`VZDiskImageStorageDeviceAttachment initWithURL:readOnly:error:`, which
leaves the caching mode automatic. Apple's containerization moved every
VZ disk to the cached mode in commit 622d102
(apple/containerization#576), after apple/container#1041, which closed
apple/container#614 and #867,, for the same symptoms under host load.

## Runs

The same build, 20 GiB, 8 vCPU, the spike kernel, pinfold init, no
balloon, one run per arm in this order. The baseline's pressure stayed
normal; all three cached runs reached warn, and cached1 briefly critical.

| Arm | Caching | Sync | Result |
|---|---|---|---|
| base | automatic | full | `Bad rss-counter` at 63 s, 130 console faults |
| cached1 | cached | full | build ended rc=0 in 397 s, no faults |
| cached2 | cached | full | build ended rc=0 in 501 s, no faults |
| fsync | cached | fsync | build ended rc=0 in 431 s, no faults |

The baseline failed while host pressure stayed normal, and the cached
runs held under warn and critical. A synthetic self-verifying load
(anonymous memory, block I/O, fork and exec, exit churn) ran 1620 s clean
on the automatic mode, but on different disk images and without the
build's vsock upload or stats stream. The trigger is not identified; the
build completed in all three cached runs.

The spec keeps full synchronization: cached plus full passed twice.

## Still open

The balloon controller under this build (the rest of check 8) is
unmeasured: these runs had the balloon off.
