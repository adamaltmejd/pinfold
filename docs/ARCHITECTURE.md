# pinfold architecture

pinfold runs a coding agent in a disposable box: a micro-VM on macOS
Virtualization.framework (VZ). The box sees only its disks and declared host
mounts (shares are writable, Git metadata included; other host mounts are
read-only), sends egress through its allowlisting proxy, and returns freed
memory to the host ([spec/runtime.md#memory](spec/runtime.md#memory)). The
binding specification spans this file, [guarantees.md](guarantees.md), and
`docs/spec/*.md`.

## Trust boundary

```text
Host (macOS 26+, Apple silicon)          | Guest (VZ micro-VM, Linux arm64)
-----------------------------------------+---------------------------------
Host user / CLI / op / Mac Rex app       |
  |                                      |
  v                                      |
pinfold owner (dispatch2 serial queue)   |
  +-- control/exec/memory <-- vsock ---->| PID 1 (initramfs, root,
  |                                      |   CAP_SYS_ADMIN+CAP_SYS_TIME)
  |                                      |   +-- exec service (host uid,
  |                                      |         no caps, work cgroup)
  |                                      |         +-- workload (no_new_privs)
  +-- egress proxy (3128) <-- vsock ---->| HTTP/TLS client (lo only, no NIC)
  |     +-- route TLS MITM, cred inject  |
  +-- Rex relay <------------ vsock ---->| Rex server (optional, project layer)
  +-- virtio-fs ------------------------>| declared mounts (ro / share)
  +-- virtio-blk ----------------------->| ro root, /tmp scratch, XFS disks
```

## Core design decisions

- **VZ micro-VM (macOS 26+, Apple silicon):** per-box arm64 Linux kernel inside
  Apple's sandboxed Virtualization service; no third-party hypervisor.
- **Vsock-only, no NIC:** blocks raw IP/DNS egress; only loopback and vsock 3128.
- **Host-side injecting proxy:** keeps route credentials off the guest, terminates
  TLS only for routed hosts, and logs every decision.
- **Named projects, persistent disks:** decouples state from host cwd; boxes stay
  disposable while project and home disks survive.
- **XFS with reflink:** fast copy-on-write cloning, and online discard that returns deleted
  space to the host as the box runs.
- **`zram` + PSI early-OOM:** absorbs memory spikes in compressed RAM alongside
  the VZ balloon without writing guest pages to host swap.
- **Separate internal VM roles:** isolates image build, convert, and format VMs
  from agent boxes and box credentials.

## Terms

- **Box**: one disposable micro-VM, described by a box spec and owned by one
  foreground `box up` process or one detached project owner.
  _Avoid_: sandbox, container, run.
- **Session**: one project command's client connection.
- **Box spec**: the JSON a caller gives `box up`.
- **Project**: a named, host-free unit identified by its project name
  (`[a-z0-9][a-z0-9._-]*`, up to 32 bytes), selected on the CLI (`NAME`,
  `-p NAME` / `--project NAME`) or via `PINFOLD_PROJECT`; never discovered from
  the host working directory. _Avoid_: repo, workspace.
- **Profile**: data that shapes a box: an optional image recipe, optional agent
  recipe, seeds, read-only shared files, optional home script, and config defaults.
- **Project home**: a project's `$HOME`, a disk (`pin-<name>-home`), belonging
  to the project from its first start or home step.
- **Disk**: a named XFS image kept for boxes. It outlives boxes that attach it;
  the host never mounts it. _Avoid_: volume, workspace.
- **Project disk**: a project's writable disk (`pin-<name>-project`), at `/work`.
  `/work/<name>` is the guest project root. _Avoid_: workspace.
- **Seed**: a profile file copied into a project home only when missing.
  Deleting it reseeds it at the next start.

## Layers

| Layer | Owns | Used by |
|---|---|---|
| core | runtime, box lifecycle, transport, proxy, images, profiles, pinned artifacts, maintenance | programmatic callers, project layer |
| project | project commands, per-project state, disks and config, herdr | the `pinfold` CLI |
| profiles | box defaults, optional image/agent recipes, home seeds, ro shared files, optional `home.sh` | applied as data |

Core knows nothing of the project layer and reads nothing from a profile's
`pinfold.toml`; the project layer reads it when building a Plan. Profiles hold
no code except pi packages and `home.sh`. See [spec/box.md](spec/box.md),
[spec/projects.md](spec/projects.md), and [spec/images.md](spec/images.md).

## Threat model

[spec/threat-model.md](spec/threat-model.md) holds the attacker model, the
controls, and what is not protected.

## Always applied

- **`/tmp` scratch image:** created fresh at each start ([Lifecycle step 4](spec/runtime.md#lifecycle))
  before box work starts: sparse 64 GiB XFS, root-owned, mode `1777`, empty,
  mounted `nodev`. Host allocation follows use
  ([Space reclamation](spec/storage.md#space-reclamation)).
  Not a Disk (no name or claim); never unmounted, trimmed, or synced.
  Image-preparation builder, converter, and formatter VMs keep a tmpfs `/tmp`.
- **Unprivileged workload:** all box work runs as host `uid:gid` with an empty
  capability bounding set and `no_new_privs`.
- **Proxy & Git env:** `NODE_USE_ENV_PROXY=1`. Shares append `GIT_CONFIG_COUNT`,
  `GIT_CONFIG_KEY_n`, and `GIT_CONFIG_VALUE_n` for exact guest-root
  `safe.directory` entries to declared Git configuration.
- **VM baseline:** no network device; read-only root disk and guest root filesystem;
  init in an initramfs; `vcpu_count` and memory from `cpus` and `memory` (defaults
  4 and `1G` in box specs; project specs name both); no host-backed swap (box VMs
  use `/dev/zram0` in-RAM swap; see [spec/runtime.md#memory](spec/runtime.md#memory));
  image `Env` under `env`; empty `/etc/resolv.conf`; `/etc/hosts` naming only
  `localhost`; read-only `/etc/pinfold/status.json` (written at boot with `box`,
  `project` (`{name, path}` or null), user `mounts` (`[{path, kind}]`, guest paths
  only), `disks` (`[{path, readonly}]`), and `egress` (`{allow, routes}` or null),
  never credentials or host-only paths); memory balloon (box VMs only); entropy device.
- **Guest PID 1:** sets `no_new_privs` on itself first and `user.max_user_namespaces`
  to `0`, requiring an effective value of `0` before readiness; failing to set
  either, or an unreadable or nonzero value, fails startup. Forks the exec service as host uid with every
  capability set empty inside a root-owned work cgroup split into `service` and
  `user` child cgroups, each with its own pids cap, so box work cannot leave
  `user` or starve the exec service. Keeps only `CAP_SYS_ADMIN` and `CAP_SYS_TIME`; thereafter
  only reaps, answers [Lifecycle step 7](spec/runtime.md#lifecycle)'s unmount (or runs it when the
  exec service ends), sets the clock, and holds the memory stream, handling no workload bytes.
- **Shutdown:** PID 1 never powers the VM off. After init answers the unmount,
  the owner stops the VM through VZ.
- **Secret placement:** no secret value in a kernel command line, VM configuration,
  image layer, disk, or persisted request (what a guest process writes is its own).
  Explicit `disk export` copies only user-requested bytes, never pinfold-forwarded
  credentials or diagnostic payloads. Spec `env` reaches the guest only on the boot
  connection, where the exec service alone reads it, never PID 1, and stays in the
  exec service's memory.
- **Mounts & `/proc`:** VZ shares `readonly` directories read-only; the controls
  above stop box work from replacing guest mounts. Box work cannot list the exec
  service's `/proc/<pid>/fd`. See [spec/storage.md](spec/storage.md).

## Runtime & subsystem map

CLI subcommands live with their subsystem spec;
[spec/projects.md#cli](spec/projects.md#cli) owns only the top-level dispatch
index and global rules.

| File | Owns | When to read |
|---|---|---|
| [guarantees.md](guarantees.md) | 12 e2e-tested invariants & controls | Adding/changing tests or contracts |
| [spec/threat-model.md](spec/threat-model.md) | Attacker model, controls, accepted risks | Security review or changing trust boundaries |
| [spec/box.md](spec/box.md) | Box spec, `box *` CLI, `from`/`op://`, run records | Editing `box` commands or admission |
| [spec/runtime.md](spec/runtime.md) | VZ runtime, lifecycle, transport, memory, time | Changing VM boot, `zram`/balloon, init |
| [spec/proxy.md](spec/proxy.md) | Egress proxy, TLS, allowlist, audit log | Touching networking, framing, or logging |
| [spec/login-routes.md](spec/login-routes.md) | Provider login routes & credential injection | Adding/editing Claude, GitHub, Pi routes |
| [spec/storage.md](spec/storage.md) | Mounts, XFS disks, claims, resize, host space, export/`cp` | Working on `disk` lifecycle or copy rules |
| [spec/images.md](spec/images.md) | Image/agent builds, internal VMs, profiles | Changing image prep or profiles |
| [spec/projects.md](spec/projects.md) | Projects, config, protected paths, Rex, CLI | Editing project layer, sessions, or `op` |
| [spec/operations.md](spec/operations.md) | `clean`, `rm`, `doctor`, upgrades, pinned artifacts | Touching GC, diagnostics, upgrades, or pins |

## Code

Rust workspace with three crates: `crates/pinfold`, `crates/pinfold-init`
(embedded static musl guest init), and `crates/e2e` (end-to-end suite).

| Target | Role |
|---|---|
| `aarch64-apple-darwin` | macOS CLI (`pinfold`) |
| `aarch64-unknown-linux-musl` | embedded Linux guest init (`pinfold-init`) |

- **Dependencies:** `tokio`, `httparse`, `serde`, `serde_json`, `toml`, `nix`
  (`socket` for vsock, `net` for proxy upstream addresses, `mount` for guest PID 1),
  `objc2`, `objc2-foundation`, `objc2-virtualization`, `block2`, and `dispatch2`
  (owner's serial queue) for VZ; `ring` (host SHA-256, box CA keys and signatures);
  `rustls` (`ring`, upstream client with `rustls-native-certs` for host roots,
  box-side server for routed hosts, SNI via `ClientHello` acceptor). CA and leaf
  certificates use a fixed DER template in pinfold. The Public Suffix List is
  embedded from `crates/pinfold/public_suffix_list.dat` via `include_str!`.
- **XDG roots:** `~/.config/pinfold`, `~/.local/state/pinfold`, and
  `~/.cache/pinfold`, honoring `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and
  `XDG_CACHE_HOME`.
