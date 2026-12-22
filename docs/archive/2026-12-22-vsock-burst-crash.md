# Connection bursts crash Apple's VM process (2026-12-22)

macOS 27.3 (26C62), Virtualization 308.3.6, pinfold 0.24.4. The guest relay's
limit avoids this Apple bug; it does not fix it.

## Signature

`com.apple.Virtualization.VirtualMachine` ends with `EXC_BREAKPOINT` on queue
`com.apple.virtualization.virtio.vsock-device:0`, top image offsets 4282948,
4284016, 2043640, 2724836. The box ends with reason `exited`, detail `error`.
All eight first reports, and the two from the held-connection runs below, match.

## Cause

The VM process runs out of descriptors. launchd's default soft limit is 256,
the idle process held 11, and each open vsock connection added one.

- Connections opened and held one at a time, with the host's cap raised out of
  the way: 243 opened, then the crash. 11 + 243 is 254.
- In steps of 10: 230 opened, then the crash.

The limit itself was not read from Apple's process; it is inferred from these
counts. The pinfold owner traps in the same way when its *hard* limit is 256:
exit 133 after `FIXME: "Handle this: Error(24) 'Too many open files'"`.

The host's cap of 64 did not help: a refused connection had already cost the VM
process its descriptor. Execs, disks and shares draw on the same 256, so about
240 execs at once should crash it too (not tried).

## Before and after

Each round, one process opens N connections to `127.0.0.1:3128`, holds them
0.3 s and exits. Execs ran in a loop meanwhile. 2 cpus, 1G.

| Binary | N | Result | Execs |
|---|---|---|---|
| 0.24.4 | 60 | survived 65 rounds | 81 of 81 |
| 0.24.4 | 200 | crashed after round 1 | 6 of 7 |
| 0.24.4 | 300 | crashed after round 3 | 13 of 13 before it |
| limit 96 | 60 | survived 64 rounds | 77 of 77 |
| limit 96 | 200 | survived 140 rounds, 45 s | 174 of 174 |
| limit 96 | 300 | survived 136 rounds, 45 s | 181 of 181 |

The two 45 s runs had a soft limit of 256 in the owner's shell, and a build that
also raised the owner's limit itself. That was dropped (below). The final build
survived 98 rounds of 200 before the run was interrupted; the 45 s run of 300
was not repeated on it. Every connection of every round opened.

Exec latency was the same with bursts of 300 and of 60 (median 0.25 s, maximum
0.30 to 0.34 s), except one 2.4 s exec in the 200 run.

Simultaneous requests to a host-service route that answers after 2 s:

| Binary | Clients | Result |
|---|---|---|
| 0.24.4 | 150 | 64 got 200, 84 got 503, 2 closed |
| limit 96 | 150 | 150 got 200, in 4.1 s |
| limit 96, final build | 300 | 300 got 200, in 8.1 s |

## Limits chosen

- **96 relays.** More than the 64 connections served before, so no set of idle
  tunnels that worked then waits now. It leaves about 150 descriptors of the
  VM process. Relays use 2 threads and 4 descriptors each: 192 of the service
  cgroup's 512 pids and 384 of its 1024 descriptors.
- **192 on the host.** A relay can close while the host still waits on the
  upstream, so a full set of new relays must fit beside a full set of old ones.
- **Backlog at somaxconn.** std's 128 drops the SYNs of clients past about 225,
  which then retry after 1 s or more.
- **Waiting instead of a 503.** With 96 tunnels all idle, a new client waits
  until one closes, at most the 300 s idle timeout. A client that never reads
  holds its relay as long. This was reasoned, not run.

## The owner's descriptor limit needs no change

At four descriptors per connection the owner was expected to fail at a soft
limit of 256. It does not: Foundation's `NSFileHandle` raises the soft limit to
2560 when Virtualization opens the first disk, seen by interposing `setrlimit`.
Owners started with a soft limit of 256 held 281 descriptors (0.24.4) and 409
(limit 96).
