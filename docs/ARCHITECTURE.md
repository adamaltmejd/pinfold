# pinfold architecture

pinfold runs a coding agent in a disposable box: a micro-VM on macOS
Virtualization.framework (VZ). The box sees only its disks and declared host
mounts (shares are writable, Git metadata included; other host mounts are
read-only), sends egress through its allowlisting proxy, and returns freed
memory to the host ([spec/runtime.md#memory](spec/runtime.md#memory)). The
binding specification spans this file, [guarantees.md](guarantees.md), and
`docs/spec/*.md`. Files in `docs/archive/` are dated, non-binding history.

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
  +-- Rex relay <------------ vsock ---->| Rex server (optional, pi layer)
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
- **XFS with reflink:** fast copy-on-write cloning and discard of free extents on stop.
- **`zram` + PSI early-OOM:** absorbs memory spikes in compressed RAM alongside
  the VZ balloon without writing guest pages to host swap.
- **Separate internal VM roles:** isolates image build, convert, and format VMs
  from agent boxes and box credentials.
- **`ring` TLS crypto:** backs `rustls`, host SHA-256, and box CA keys/signatures
  (serialized with fixed DER templates).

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
| core | runtime, box lifecycle, transport, proxy, images, profiles, pinned artifacts, maintenance | programmatic callers, pi layer |
| pi | project commands, per-project state, disks and config, herdr | the `pinfold` CLI |
| profiles | box defaults, optional image/agent recipes, home seeds, ro shared files, optional `home.sh` | applied as data |

Core knows nothing of pi and reads nothing from a profile's `pinfold.toml`; pi
reads it when building a Plan. Profiles hold no code except pi packages and
`home.sh`. See [spec/box.md](spec/box.md), [spec/projects.md](spec/projects.md),
and [spec/images.md](spec/images.md).

## Threat model (summary)

The primary threat is an agent reaching host data via files, credentials, or
network position. Prompt injection can turn the agent against the user, and
hostile models are untrusted; a share deliberately exposes selected host files.

| Control | Effect | Spec |
|---|---|---|
| No network | Loopback only; one vsock port (3128) to the box's proxy. | [box](spec/box.md) |
| Egress proxy | Default deny, allowlist by name, all decisions logged; TLS MITM on routes sets `Host` and injects host credentials. | [proxy](spec/proxy.md) |
| Kernel boundary | One VM per box with its own guest kernel. | [runtime](spec/runtime.md) |
| No privilege | No privilege gain; read-only root; only PID 1 stays root. | [below](#always-applied) |
| VMM confinement | VM runs in Apple's sandboxed Virtualization service (unconfigured by pinfold). | [runtime](spec/runtime.md) |
| Host files | Direct access reaches only declared mounts and disks; share admission rejects disallowed paths; `cp` and `disk export` have separate rules. | [box](spec/box.md), [storage](spec/storage.md) |
| Profiles & config | Admission excludes protected configuration and profile paths from folders and shares. | [projects](spec/projects.md#protected-paths) |

Key boundaries **not** protected (see [spec/threat-model.md](spec/threat-model.md)
for the complete list):

- **Allowed data channels:** contents of a project folder or share can be sent
  to any allowed host or model endpoint; writes to allowlisted services are allowed.
- **Host execution:** host tools running box-written files (Git hooks/config,
  scripts, editor tasks, symlink targets) are outside containment; box work uses host uid.
- **Share hazards:** no snapshot, conflict detection, or protection against
  deletion, concurrent Git edits, or hard links pointing outside the share.
- **Route authority & Rex:** a route grants its credential's authority to all
  box processes within its `methods`/`paths` scope; the Rex relay accepts
  notifications, focused clipboard writes, and loopback link forwarding.
- **Trusted inputs & accepted risks:** image recipes and the first `op` on `PATH`
  (and its readable items) are trusted; the VZ memory balloon surface and CDN
  fronting on non-routed hosts are accepted risks.

## Always applied

- **`/tmp` scratch image:** created fresh at each start ([Lifecycle step 4](spec/runtime.md#lifecycle))
  before box work starts: sparse 64 GiB ext4, root-owned, mode `1777`, empty, no
  `lost+found`, mounted `nodev`. Host allocation grows to peak use and is freed
  only with the box's state directory.
  Not a Disk (no name, claim, or clean mark); never unmounted, trimmed, or synced.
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
  credentials or diagnostic payloads. Spec `env` reaches the guest only over the exec
  connection after boot and stays in the exec service's memory.
- **Mounts & `/proc`:** VZ shares `readonly` directories read-only; the controls
  above stop box work from replacing guest mounts. Box work cannot list the exec
  service's `/proc/<pid>/fd`. See [spec/box.md](spec/box.md).

## Runtime & subsystem map

pinfold targets macOS 26+ on Apple silicon only, running one VZ VM per box with
a pinned arm64 Linux kernel. Preflight refuses startup as `runtime` on older
macOS (`macos`), without `com.apple.security.virtualization` (`entitlement`), or
with a state root off APFS (`apfs`); inventory and cleanup still work on older
macOS. Cancellation reaps helpers and joins workers before teardown (DNS lookups
have a 10 s deadline, 192 in-flight cap per process; unmount has a 30 s deadline);
see [spec/runtime.md](spec/runtime.md).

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
| [spec/storage.md](spec/storage.md) | Mounts, XFS disks, claims, resize, trim, export/`cp` | Working on `disk` lifecycle or copy rules |
| [spec/images.md](spec/images.md) | Image/agent builds, internal VMs, profiles | Changing image prep or profiles |
| [spec/projects.md](spec/projects.md) | Projects, config, protected paths, Rex, CLI | Editing pi layer, sessions, or `op` |
| [spec/operations.md](spec/operations.md) | `clean`, `doctor`, `update`, pinned artifacts | Touching GC, diagnostics, upgrades, or pins |

## Guarantees

Each row maps 1:1 to a test in `crates/e2e/tests/e2e/`. Gaps are cut rows.

| # | Guarantee | Spec | E2E test |
|---|---|---|---|
| 1 | [Loopback only](guarantees.md#g1) | [box](spec/box.md) | `network::box_has_no_network_but_loopback` |
| 2 | [Allowlisted hosts](guarantees.md#g2) | [proxy](spec/proxy.md) | `network::only_allowlisted_hosts_get_through` |
| 5 | [No privilege gain](guarantees.md#g5) | [always applied](#always-applied) | `privilege::nothing_can_gain_privileges` |
| 8 | [Owner death fails closed](guarantees.md#g8) | [runtime](spec/runtime.md#fail-closed-owner-death) | `owner::losing_the_owner_fails_closed` |
| 11 | [Disk persistence](guarantees.md#g11) | [storage](spec/storage.md) | `disk::disks_persist_and_attach_exclusively` |
| 15 | [Safe cleanup](guarantees.md#g15) | [ops](spec/operations.md) | `clean::cleanup_removes_only_pinfolds_garbage` |
| 26 | [Host credentials](guarantees.md#g26) | [login](spec/login-routes.md) | `credentials::credentials_stay_on_the_host` |
| 38 | [Egress audit log](guarantees.md#g38) | [proxy](spec/proxy.md), [box](spec/box.md#run-records) | `records::every_egress_decision_is_recorded_or_the_box_stops` |
| 44 | [Build VM isolation](guarantees.md#g44) | [images](spec/images.md) | `build::image_work_stays_in_its_own_vm` |
| 45 | [Safe export & `cp`](guarantees.md#g45) | [storage](spec/storage.md) | `disk::disk_export_writes_only_a_new_destination` |
| 47 | [Shared project box](guarantees.md#g47) | [projects](spec/projects.md) | `sessions::a_projects_sessions_share_one_box` |
| 48 | [Share confinement](guarantees.md#g48) | [storage](spec/storage.md#mounts-and-share-admission), [projects](spec/projects.md#protected-paths) | `share::a_share_reaches_only_its_folder_and_a_protected_path_is_refused` |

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
