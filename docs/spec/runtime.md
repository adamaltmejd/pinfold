# Runtime, lifecycle, and transport

Owns platform preflight, VM lifecycle, vsock/socket transport, VM liveness, memory management, wall-clock sync, and process supervision. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Platform and preflight

pinfold runs only on macOS 26+ on Apple silicon, driving Virtualization.framework (VZ): one VM per box with a pinned arm64 Linux guest kernel. Each VM executes in Apple's sandboxed Virtualization service, which pinfold does not configure. `doctor` reports the runtime ([operations.md](operations.md)).

Preflight refuses box startup with `reason: "runtime"` and one of these tokens:

| Token | Condition |
|---|---|
| `macos` | macOS older than 26 |
| `entitlement` | Binary not signed with `com.apple.security.virtualization` |
| `apfs` | State root not on APFS (required for `/tmp` cloning) |

There is no unsigned fallback; the release binary is signed. Inventory and cleanup remain available on older macOS.

Cancellation reaps preparation helpers and joins startup, proxy, and diagnostic workers before completed teardown, except a host DNS lookup still in the system resolver (see [proxy.md](proxy.md) for the lookup timeout, concurrency cap, and abandonment contract).

## Lifecycle

1. **Claim**: claim the box name with a per-user lifetime lock, independent of XDG and `HOME`, and hold it through runtime removal, child reaping, and state cleanup. Record a fresh generation and state directory, and label the box with that generation. Acquisition waits up to `10 s` through contention (including maintenance probes) and is signal-cancellable; still held at the deadline refuses as `name-in-use`. Abandoned partial claims are reclaimable. Nothing (seeds, disks, proxy, box) is created before the claim.
2. **Disks**: claim the box's disks ([storage.md](storage.md)), creating new ones. Record their attachments before any preparation write. Reused disks retain their contents. Attach disks and mounts parent first, creating a generated mount's missing parents as the box user without changing existing ownership. A failed start rolls no disk back: a created disk stays unfilled unless the guest reported ready. Ordinary directory population already created is retained; a symlink or non-directory anywhere along a generated path fails startup.
3. **Sockets**: bind each runtime socket under a name holding the generation, in the checked host socket directory, `/private/tmp/pinfold-<uid>`, independently of state-root length. The claim is published first, so a sweep never takes a starting box's socket for a leftover.
4. **Boot**: boot the VM under `pinfold init` with each mount as a virtio-fs device (`readonly` mounted read-only) and a new `/tmp` scratch image ([ARCHITECTURE.md#always-applied](../ARCHITECTURE.md#always-applied)).
5. **Guest init**: `pinfold init` mounts the disks, then relays `127.0.0.1:3128` to the vsock port and reports ready (its exec service handles relay, exec, and the ready report). PID 1 creates each mount point without following a symlink: a symlink along its path (from the image or left on a disk by a box) fails startup and PID 1 creates nothing through it; host admission does not inspect the image tree. Disks attach only at boot; nothing attaches or detaches one later. PID 1 then puts box work in the always-applied state ([ARCHITECTURE.md#always-applied](../ARCHITECTURE.md#always-applied)). Before ready, the box copies the profile's missing home seeds as the box user.
6. **Proxy env**: when `egress` is present, `exec` work runs with the proxy variables ([proxy.md](proxy.md#overview-and-listener)).
7. **Teardown**: init ends box work via the work cgroup's `cgroup.kill`, syncs and trims each writable disk ([storage.md](storage.md#space-reclamation)), and unmounts the disks (`30 s` absolute deadline). It syncs them even when box work does not end within `10 s`, which fails the unmount. A start that ends before the guest has its seeds and environment, or because the guest failed, skips all this: no box work ran, and nothing in the guest would answer. The owner stops and removes the box, releases the disks, and deletes the socket.

The box owner runs steps 1–5, holds the proxy, and runs step 7 on shutdown. Public `box exec` and project commands are admitted only after steps 1–5 complete.

### Fail-closed owner death

An abnormal end leaves its claim in place; pinfold recovers nothing automatically, except that a build retires a dead build's claim on its cache. A dead owner's claim keeps its disks attached; `box list` shows `unclean`, and conflicting starts refuse until `clean`, `box down NAME`, `pinfold stop`, or `pinfold rm` retires it. A claim is retired at least `5 s` after first seeing the owner dead, once no VM holds an image (see [VM liveness](#vm-liveness)). A detached project owner uses the same lifecycle. A reboot voids every claim ([box.md](box.md#box-down)).

### Pause

The owner pauses a box's VM through VZ while the host is low on disk space ([storage.md](storage.md#low-host-space)). VZ's own state decides, at every read, so a pause or resume VZ refuses is tried again. The guest and its clock stand still; connections stay open, and no heartbeat is sent. On resume the clock catches up ([Time](#time)).

- A new exec waits, and its client prints why on stderr; it never runs if the client leaves first. `box stat` fails, saying why. A command already running stalls without a message.
- A stop resumes the VM before the unmount and does not pause it again.
- Owner death ends a paused VM like a running one.

## Transport

### vsock channels and heartbeat

- The proxy listens on the VM's vsock device for host port `3128`.
- The host listens for init's boot connection only until the box is ready, then closes that listener. Once ready, no other host port listens, so a guest connection to CID 2 on any other port is reset.
- Exec, the memory stream, and the unmount request are connections the owner opens to guest listeners. Only the host can connect to a guest listener.
- The host never half-closes an exec connection; stdin's end travels as a frame.
- The owner opens the memory stream before `ready` (a start without it fails), holds it for the VM's life, and writes a heartbeat carrying the host wall clock every `100 ms`, except while the VM is [paused](#pause), without blocking ([Time](#time)). Because a guest restart raises no VZ callback, the stream ends at the next heartbeat.

The owner handles VZ state callbacks and memory-stream end on one serial queue:

- An unrequested stop reported by VZ ends the box as `exited`, detail `stopped`.
- A stream end before a successful unmount reply is classified by the VM's VZ state: stopped → reason `exited`, detail `stopped`; errored → reason `exited`, detail `error`; running → `restarted` (the owner then stops it); anything else → reason `exited`, detail `error`.
- If the exec service ends, which box work can cause, init runs step 7's unmount without the trim, so completed writes reach the disks. It then answers a stop sent meanwhile with the unmount's result; without one it ends the VM, and the box ends as `restarted`.
- An event handled before the boot handshake completes follows `failed` ([box.md](box.md)); a later one may be `exited` after `ready`.
- An end classified before a successful unmount reply is the run's `down` reason and terminal record even during a requested stop. Only an audit failure takes precedence, including in client notifications and during teardown.

### Host sockets and cleanup

- The host socket directory and the [claims directory](box.md#box-down) are user-owned `0700`; sockets are `0600`. The host socket directory holds no regular file, since macOS deletes old ones there.
- The host socket parent is root-owned and either sticky or not writable by other users. The claims directory's parents are the user's, under the same rule. Neither path is followed through a symlink. Unsafe paths refuse as `runtime-path`.
- Socket paths must fit the platform address structure, including suffixes and terminator.
- Cleanup checks socket type and UID regardless of mode. A sweep removes a socket named for a generation only when no claim of any state root records that generation, and preserves every other name.
- Once the runtime has stopped, its name-locked dead claim is retired. Before deleting other generation resources, confirmed runtime removal is recorded by marking the owner record retiring; box and builder cleanup resume from that record even after the state directory is gone. Pruning reports each failure and continues.

### VM liveness

A VM runs in Apple's Virtualization service, not as the owner's child, and holds an exclusive `flock` on each image it writes (including `/tmp`) for its whole life.

- A VM is alive while any read-write image its claim records refuses a nonblocking shared lock: a box's disks and `/tmp` image, a build job's work disk, and a formatter's target disk (recorded before the formatter starts).
- A VM holds a shared `flock` on its read-only root. An image whose root refuses a nonblocking exclusive lock is in use, whatever the claims say.
- Liveness that cannot be probed retires nothing.
- Readiness requires the claim's own VM alive.
- Inventory reports per-box errors and lists an unprobeable box as `running`. Inventory and measurement report bad records and continue.
- A resource decision consults only claims that can reference that resource; recovery of other verified-dead claims continues.

## Memory

`memory` is a box's ceiling. A running box returns freed guest memory to the host on a best-effort basis; the guest may still grow to `memory` at any time.

- **Virtio memory balloon**: each box VM carries VZ's traditional virtio memory balloon starting at `0` that deflates when the guest would otherwise run out of memory. Builder, converter, and formatter VMs carry none.
- **Balloon policy**: the owner shrinks the balloon only under host memory pressure (`kern.memorystatus_vm_pressure_level`), using `MemAvailable`, balloon size, and memory PSI streamed each second by PID 1 over vsock. It deflates fully once host pressure stays normal for `30 s`, or when guest memory PSI shows pressure. Page cache alone triggers no shrink until the first full deflate; afterward, the next pressure spell shrinks the guest back toward its use.
- **Compressed swap**: each box VM initializes `/dev/zram0` as LZ4-compressed swap at half of guest RAM during boot, with no host disk writes.
- **Early-OOM killer**: in `exec_service`, when `Balloon == 0`, `MemAvailable < 5%` of `MemTotal`, and `/proc/pressure/memory` `full avg10 >= 50%` for `10` consecutive seconds, `exec_service` sends `SIGKILL` to the single process in `/sys/fs/cgroup/work` with the highest `VmRSS + VmSwap` whose `oom_score_adj` is not `-1000`, then waits `15 s` before killing again. This cuts short memory-thrash stalls without adding `CAP_KILL` to PID 1 or killing the exec service or sibling processes.
- **OOM score immunity**: every process started in a box through `exec` starts with `oom_score_adj` `1000`. Unprivileged work and its descendants may lower it to `-999`, but cannot obtain score-based OOM immunity through either `oom_score_adj` or the legacy `oom_adj` interface. The exec service remains protected at `-1000`.

## Time

A box's wall clock tracks the host's; no guest process uses the network for time.

- PID 1 compares guest `CLOCK_REALTIME` with the newest heartbeat waiting on the memory stream and steps it when the two differ by more than `1 s`. It steps back only after heartbeats have asked for it for `1 s`, so one read late never sets the clock to an old time.
- While PID 1 reads the stream, within `2 s` of any host clock change (including host sleep), the guest clock is within `1 s` of the host's plus delivery latency.

## Process supervision

### Terminals and ownership

- Project commands use a TTY when stdin and stdout are both terminals; public `box exec --tty` forces one.
- Host `TERM` and `COLORTERM`, when present, override box defaults for that command.
- Host dimensions are sent only when stdout is a terminal and both values are nonzero; redirected stdout sends no size and is not a setup failure.
- Raw mode on a real host terminal is established before dispatch and must succeed. Initial guest dimensions are applied once before the command starts; a required guest terminal ioctl failure fails execution. Later host resizes reach the guest terminal while the command runs.
- Each project client owns its terminal and command transport. Only pinfold changes the caller's terminal, restoring only what it changed (not after process-killing signals). Diagnostics are never written to a file.
- The detached owner uses `/` as its working directory and retains only configuration roots/selectors, referenced static sources, and the `PATH` needed by runtime and host helpers.

### Streams and stdio copiers

- Framed streams bound queued data with consumption credits. Command input cannot block window changes or status.
- Non-TTY execution preserves separate byte streams. Closing a non-TTY output consumer closes that guest stream's pipe reader so its writer observes `SIGPIPE`.
- Stdio copiers are threads of the client. They never change the flags of the caller's descriptors, which other processes may share. Cancellation stops them; one blocked on the caller ends with the client.

### Departure and background children

- When a project client departs, its unprivileged guest helper sends `SIGTERM` to that command's process group, then `SIGKILL` `2 s` later if it remains. A terminal departure first closes its PTY master, hanging up the guest terminal.
- Client signals, Leave after a signal, lease EOF, and control connection loss are departures. The guest helper watches connection loss independently of command I/O. Helper setup or relay failure also ends the command group and reaps its leader.
- The process group comes from the helper's own child, never workload data. Other sessions, the helper, and the relay are untouched.
- A command that closes its terminal keeps running, and its status is its own; the guest terminal stays open until it exits or its project client departs.
- Everything a command wrote before it exited reaches a caller that keeps reading, however slowly. Closing a non-TTY output, cancellation, or departure ends delivery at once.
- Normal command completion leaves background children running. Output that is still open `1 s` after exit ends with what its pipe or terminal then holds; pinfold cannot tell a background child's bytes there from the command's. Later output is discarded. pinfold does not signal a surviving process holding output or a terminal, and its guest relay ends when the last such descriptor closes.
- For `box exec` and project commands, the caller receives the command's status once that output is delivered.
- A process that leaves the command's process group (or, in a terminal session, ignores hangup after leaving it) may keep running. `pinfold stop` ends everything.
- TTY `Ctrl-C` and `Ctrl-\` remain terminal input. Plain stdin EOF is not departure. Public `box exec` sends no signal on departure.

### Exit codes

- Observed command exit codes pass through, including `125`, `126`, and `127`; `128+n` for a command's signal death.
- Project setup failure before the command starts (including cwd, terminal setup, or executable lookup) exits `125`.
- External box teardown or an accepted shutdown during startup exits `125` when no command completion was observed.
- Host stop handling uses `128+n` only for a signal received by the pinfold process.
- An observed command status survives relay failure, cancellation, leave, and teardown failure (the last two are reported on stderr and in the run record). A completed exec result is checked before a ready shutdown or signal.
- Terminal-restoration failure preserves an observed nonzero command status and changes observed success (`0`) to `125`.
