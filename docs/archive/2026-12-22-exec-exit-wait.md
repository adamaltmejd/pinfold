# Exec exit wait (2026-12-22)

Every `box exec` and project command ended with one or more fixed 100 ms
sleeps.

## Cause

Two waits checked a helper process once, just after the event that makes it
exit, and then slept a full 100 ms if it was still alive. It usually was.

- `core/runtime/exec_transport.rs`: after the box ended the connection, the
  client closed its stdio copiers and waited for them to exit.
- `core/runtime/sockets.rs`: after the forked socket helper reported its
  connect or bind, the caller waited to reap it.

## Change

Both use `ExitWait`, which waits 1 ms and doubles to 100 ms. The deadlines and
the cancellation check between waits are unchanged.

## Measurement

`pinfold box exec BOX -- true`, wall time in ms, debug builds, one running box
(2 CPUs, 1 GiB) on an Apple silicon Mac in ordinary use. The two binaries
alternated, 50 runs each, with the order swapped every round.

| Build | min | p50 | p90 | max |
|---|---|---|---|---|
| before (5fe6661a) | 126 | 238 | 252 | 638 |
| after | 12 | 30 | 50 | 60 |
