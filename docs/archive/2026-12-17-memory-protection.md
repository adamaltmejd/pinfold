# Guest zram swap and PSI early-OOM (2026-12-17)

## Context

During a `regkit` workload on `v0.24.0` (8 vCPUs, 16 GiB RAM, 10 `claude`
sessions, 4 `rustc`, `vite`, and `reg-build`), `reg-build` (pid 32325) grew to
10,633,052 kB anon-RSS (~10.1 GiB), pushing `inactive_anon` to 15.9 GiB with
`Balloon: 0kB` and 0 swap. Before the kernel OOM killer terminated `reg-build`
at `t=6107 s`, the box stalled in page-cache reclaim for ~4–5 minutes:

- `/proc/pressure/memory` `full avg300` = `80.86%` (`some avg300` = `82.01%`)
- `kswapd0` consumed `9m24s` of CPU; load average peaked at `64.23`
- Host `VirtualMachine` pegged `786.7%` CPU (host memory stayed 48% free)
- `active_file` was `388 kB`, `inactive_file` `11,800 kB` (executable pages thrashing)

Pinfold's cgroup and balloon isolation held (`Balloon: 0kB`, `init` and
`rex-server` survived, and `reg-build` in `/work` was killed with
`oom_score_adj=1000`).

## Changes

- **Guest kernel (`#719`, `guest-kernel-6.18.57-fa84de540b74`):** enabled
  `CONFIG_ZRAM=y`, `CONFIG_ZRAM_BACKEND_LZ4=y`, and `CONFIG_ZRAM_DEF_COMP_LZ4=y`
  (`CONFIG_SWAP`, `CONFIG_ZSMALLOC`, `CONFIG_THP_SWAP`, and `CONFIG_LZ4_DECOMPRESS`
  were already enabled). Guarded in `guest-kernel/build.sh`.
- **Kernel pin & init (`#720`):** pinned `6.18.57+fa84de540b74` in
  `crates/pinfold/vmm.toml` (`sha256:d607417c2b4cb99f8396e59f87fa02d02dc410e9b171778edaa47fec8f70ca8f`).
  - `enable_zram()` runs in box VM PID 1 before fork, temporarily remounts
    `/sys` rw to set `/dev/zram0` `disksize` to half of `MemTotal`
    (page-aligned), restores `/sys` `MS_RDONLY`, writes a minimal Linux swap v1
    header directly (no `mkswap` binary), and calls `swapon("/dev/zram0", 0)`.
    Builder, converter, and formatter VMs are unchanged.
  - `early_oom()` runs as a thread inside the unprivileged `exec_service`
    (`oom_score_adj` `-1000`) so PID 1 keeps only `CAP_SYS_ADMIN` and
    `CAP_SYS_TIME` (Guarantee 5 unchanged). When `Balloon == 0`, `MemAvailable`
    is below 5% of `MemTotal`, and `/proc/pressure/memory` `full avg10` stays
    at or above 50% for 10 consecutive seconds, it sends `SIGKILL` to the single
    process in `/sys/fs/cgroup/work` with the highest `VmRSS + VmSwap` (skipping
    PID 1, itself, and any `oom_score_adj == -1000`), logs the kill to stderr,
    and waits 15 s before killing again.

## Verification

Live smoke tests on a `512M` (`485 MiB` `MemTotal`) box with the built binary:

- `/dev/zram0`: `248,444 KiB` (`242 MiB`) partition, `comp_algorithm = [lz4]`,
  `disksize = 254,410,752`.
- `/sys` remained `ro,nosuid,nodev,noexec,relatime`; PID 1 `CapEff` remained
  `0000000002200000` (`CAP_SYS_ADMIN | CAP_SYS_TIME`).
- Allocating `550 MiB` of patterned text succeeded (`exit 0`); `zram0`
  absorbed `107,900,928` bytes uncompressed (`1,615,976` bytes compressed,
  `2,650,112` bytes `mem_used_total`).
- `early-oom` thread confirmed running inside `exec_service`
  (`/proc/105/task/106/comm`).
- An incompressible `/dev/urandom` hog was killed (`exit 137`) in `4.1 s` while
  a bystander `sleep 300` and `exec_service` survived.
- CI on `#720`: `macOS check` `2m18s`, `macOS e2e` (all 12 tests) `3m3s`.
