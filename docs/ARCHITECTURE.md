# pinfold architecture

pinfold runs a coding agent in a disposable box: a micro-VM,
Virtualization.framework (VZ) on macOS and Firecracker on Linux. The box
sees its disks and declared host mounts. macOS shares expose host files
writable, Git metadata included; other host mounts are read-only. Network
egress uses the box's allowlisting proxy. A running box returns freed
memory to the host (Memory).

## Terms

**Box**: one disposable micro-VM, described by a box spec and
owned by one foreground `box up` process or one detached project owner.
_Avoid_: sandbox, container, run

**Session**: one project command's client connection. A temporary crossing
connection also retains the project box.

**Box spec**: the JSON a caller gives `box up`.

**Project**: a main Git checkout’s canonical root, including its linked
worktrees beneath that root, else the canonical invoking folder. A linked
worktree is admitted only when its common Git directory is that main root’s
`.git`. External linked worktrees and separate Git directories are
refused. A moved or renamed project has a new identity and no configuration.
_Avoid_: repo, workspace

**Project name**: the project root's folder name, each character outside
`[A-Za-z0-9._-]` replaced by `-`, cut to 32 bytes; `root` for `/`. It
does not depend on the caller's folder and changes only with the project's
identity. Two projects can share one.

**Project id**: the project name, `-`, and 12 hex digits of the SHA-256
of the canonical root. One project has one id.

**Profile**: data that shapes a box: an optional image recipe, an
optional agent recipe, seeds, read-only shared files, an optional home
script, and config defaults.

**Project home**: a project's `$HOME`, a disk. It belongs to the project
from its first start or home step.

**Disk**: a named ext4 image pinfold keeps for boxes. It outlives the
boxes that attach it; the host never mounts or reads it.
_Avoid_: volume, workspace

**Project disk**: a disk project's writable disk, at `/work`. Its folder
`/work/<name>`, `<name>` the project name, is the guest project root, the only folder that
crosses (Git).
_Avoid_: workspace

**Seed**: a profile file copied into a project home only when missing.
Deleting it there reseeds it at the next start.

## Layers

| Layer | Owns | Used by |
|---|---|---|
| core | runtimes, box lifecycle, transport, proxy, images, profiles, pinned artifacts, maintenance | programmatic callers, pi layer |
| pi | project commands, per-project state, disks and config, herdr | the `pinfold` CLI |
| profiles | box defaults, optional image and agent recipes, the agents' home seeds, an optional home script | applied as data |

Core knows nothing of pi. It owns branch crossing (Disks).
Core reads nothing from a profile's `pinfold.toml`; the pi layer reads
it when it writes a box spec. Profiles hold no code except pi packages and `home.sh`.

## Threat model

The primary threat is an agent reaching data available to the host through
its files, credentials or network position. Prompt injection can turn the
agent against the user. Hostile models are also untrusted. A share
deliberately grants access to selected host files.

| Control | Effect |
|---|---|
| No network | No interface but loopback. One vsock port to the box's own proxy. |
| Egress proxy | Default deny, allowlist by name, every decision logged. TLS to a routed host ends at the proxy, which sets `Host` and replaces the box's credentials with the host's. |
| Kernel boundary | A VM per box, with its own guest kernel. |
| No privilege | Box work cannot gain privileges, and the root is read-only (Always applied). Only the guest's PID 1 stays root. |
| VMM confinement | On Linux the VMM runs as the user in a jail the box owner builds: it reaches only its own VM's files. On macOS it runs in Apple's sandboxed Virtualization service, which pinfold does not configure. |
| Host files | Direct guest filesystem access reaches only declared mounts and disks. A writable share exposes its host files, Git metadata included, to modification. Share admission rejects the sources and destinations specified under Mounts. Disk crossing and explicit export retain their separate rules. |
| Profiles and configuration | Directory admission excludes protected configuration and profile paths from projects, their folders and shares (Configuration, Mounts). |

Not protected:
- A project's folder (Configuration) exposes all its readable
  contents to the box, which can send them to any allowed host. A folder
  whose path lies inside a directory another box can write, or under a
  home directory reached through such a directory, is chosen by that box.
  A bind mount of part of a project or a protected path is not recognized
  as inside it. A share folder is also a share.
- An agent with a model API can put the project's contents, or any
  share's, in a prompt to an allowed model endpoint.
- A share exposes all its readable contents, including ignored and untracked
  files, Git history and repository configuration. Working files have no
  protection against deletion, corruption or concurrent edits, no conflict
  detection and no atomic snapshot. Reads may be stale or internally inconsistent, box Git reads can
  fail after host Git writes, and a failed write may still damage a file.
  No fixed visibility or recovery delay is guaranteed. A share file
  hard-linked to a file outside the share, Git objects from a local clone
  included, can be changed in place through the share.
- The memory balloon (Firecracker's device on Linux, VZ's on macOS) is
  guest-reachable VMM surface that a box without it would not have. It is
  accepted for memory return (Memory).
- Host execution or interpretation of box-written files is outside
  containment. This includes hooks and hook managers, build and package
  scripts, editor tasks and extensions, shell integrations, and Git
  configuration and attributes read by host tools. Attributes can select
  filters already configured on the host. The box writes Git hooks and
  configuration that run on the host at the user's next Git command.
  Matching ownership is no defense because box work uses the host uid.
- Host and box Git in one share. A host Git command that rewrites the index
  (`git status`, `git diff`, `git add`, `git commit`) while the box uses Git
  can make a box commit record other files as deleted and exit 0.
  `GIT_OPTIONAL_LOCKS=0` stops host `git status`, not `git diff`, from
  rewriting the index. Host commits while the box commits still drop
  commits from the branch and record files as deleted, and a box commit
  within about a second of a host commit can drop the host commit.
  Lost commits survive only in the reflog or as dangling objects, if at all.
- There is no cross-box coordination. A box-created nested `.git` can change
  the project selected by discovery, including a linked worktree’s selected
  main root, and cause a missing-configuration refusal.
- Symlinks resolve in the guest namespace and do not grant access to an
  otherwise unmounted host path; they can reach other paths already
  available in the box. Host tools following box-written symlinks can reach
  outside the share. Checking a file before using it is not an execution
  boundary: another process can replace it between the check and use.
  Host creation of aliases or replacement of admitted mount sources during
  a run is outside the admission guarantee.
- What the host does with fetched refs: merging, checking out, building
  or opening them runs the box's content as the user (host execution,
  above).
- The Git remote's guarantee ends at refs under `refs/remotes/box/*` and
  new tags under `refs/tags/*`, and Git writes them:
  - A refspec on the command line that maps a ref to another name
    (`git fetch box main:other`, a branch to a tag, a tag to another tag)
    and `git pull box` write, and with prune delete, the user's own
    branches or tags, and `git pull` checks out box content.
  - With `--prune` or `fetch.prune`, the box deletes `box/*` branches by
    deleting its own.
  - A fetched box tag is the user's tag: `push.followTags` may publish it
    to another remote. One named like a host branch makes that short name
    ambiguous, so `git push box main` fails until it is deleted.
  - The fetch lists host tags as they stood when the helper read them: a
    host tag created or moved during a pruning or tag-forcing fetch may be
    deleted or reset.
  - A box branch named `HEAD` lands as `refs/remotes/box/HEAD`, so `box`
    names a commit the box chose.
  - A fetch may update some `box/*` refs and fail others, such as `x/y`
    beside an existing `box/x`. `--atomic` moves none, but leaves the
    checked objects in the repository.
  - Git's own fetch behaviour applies: it writes `FETCH_HEAD`, may run
    auto maintenance, and may fetch submodule commits the box's history
    names from the submodules' own remotes.
- CDN fronting beyond the SNI check on hosts that are not routed.
- Allowlisted services that accept writes (GitHub with a token, registries).
- A login or injecting route gives every process in the box the host
  credential's authority over every path and method permitted by its
  optional `methods` and `paths` scope (every path and method when omitted)
  at each host it serves, for every request any client sends there. It does
  not restrict provider operations inside an allowed path, inspect request
  bodies, guard against upstream double-decoding (`%252e`), query-parameter
  method overrides (`_method`), or upstream-specific path normalization
  beyond single-encoded `/`, `\`, `.`, `;` and control characters, or
  prevent an upstream from returning credentials in its response.
- A box that does not trust its CA, or pins certificates, cannot reach
  routed hosts. Trust in the box is configuration, not a control.
- Configuration is keyed by the project id (Terms). Another repository
  placed at that path gets its configuration.
- The Rex relay (pi layer, Rex) lets the box's Rex server reach the Mac Rex
  app. Accepted: macOS notifications the guest raises;
  clipboard writes while the guest's window is in front; following a link
  from the box, where a click on a loopback link makes the app forward a
  Mac loopback port into the box and open a guest-served page in the Mac
  browser, outside the box proxy; and Rex's own enforcement, which can
  change with a Rex build or a setting changed after the host is added.
- Image recipes are caller-trusted software. Builds use the separate
  image-preparation role below. An image build holds no credential, so its proxy
  lets any name out; only the address refusals bound it.
- pinfold trusts the first `op` on the launching user's `PATH`, run with
  that user's environment, as it trusts that environment for `from`. A
  profile or project file can name any 1Password item the user's `op`
  session can read, and pinfold puts its value where the file says: in
  the box's environment or in a route's header to the route's origin. A
  box spec a caller hands `box up` can equally name any such reference.

## Runtimes

One runtime per OS, not configurable:

| Host | Runtime | Kernel |
|---|---|---|
| macOS 26+ | Virtualization.framework, driven by pinfold; the VM runs in Apple's sandboxed service | one VM per box, pinned guest kernel (arm64) |
| Linux | Firecracker, pinned (Pinned artifacts), run as the user in pinfold's VMM jail | one VM per box, pinned guest kernel |

`doctor` reports the runtime.
Cancellation reaps preparation helpers and joins startup, proxy and diagnostic
workers before completed teardown, except a lookup still in the system
resolver. Host name lookup has a ten-second deadline. At most 64 may be
outstanding per process; a full budget fails as a lookup timeout does.
Cancellation discards a result without dialing.
An abandoned lookup holds nothing of pinfold's: no credential, socket, lock
or policy reference. Unmount has a 30-second absolute deadline.

Preflight refuses box startup on a macOS older than 26, with the token
`macos`. Inventory and
cleanup remain available there.

macOS is Apple silicon only. Preflight requires a pinfold executable
signed with the `com.apple.security.virtualization` entitlement and a
state root on APFS, which `/tmp` cloning needs (Disks). The release
binary is signed and `update` installs it unchanged. Without the
entitlement or APFS, `up` is refused as `runtime`, with the token
`entitlement` or `apfs`. There is no unsigned fallback.

Linux is x64 only. Preflight requires, each named by its token: a user
other than root (`root`), `/dev/kvm` readable and writable by the user
(`kvm`), unprivileged user namespaces (`userns`),
Landlock ABI 5 or later, Linux 6.10+ (`landlock`), `mkfs.ext4` from
e2fsprogs (`mkfs`), and a statically linked pinfold executable
(`static`): it is also the guest init, so one with a `PT_INTERP` program
header is refused before any disk is prepared. Without one, `up` is
refused as `runtime`, naming each missing requirement's token; there is
no unjailed fallback.

Where AppArmor restricts unprivileged user namespaces
(`kernel.apparmor_restrict_unprivileged_userns=1`, Ubuntu 24.04+'s
default), the jail needs pinfold's AppArmor profile. It is unconfined
except that it grants `userns`, and it attaches to pinfold's installed
executable path. `pinfold apparmor-profile` prints it; loading it needs
root once, and pinfold never runs as root. Without it, `up` is refused
as `runtime` with its own token, `userns-apparmor`, chosen from the
sysctl rather than the failing call.

## Box

### Lifecycle

1. Claim the name with a per-user lifetime lock, independent of XDG and
   `HOME`. Hold it through runtime removal, child reaping and state cleanup.
   Record a fresh generation and state directory; label the box
   with that generation. Claim acquisition waits up to ten seconds through
   contention, including maintenance probes, and is signal-cancellable.
   A name still held at the deadline is `name-in-use`; abandoned partial
   claims are reclaimable. Nothing (seeds, disks, proxy, box) is created
   before the claim.
2. Claim the box's disks (Disks), creating any that are new. A new
   disk's `from` is size-checked here. Record writable disks unclean and their
   attachments before any preparation write. Remove only an empty
   formatter-created `lost+found` on a fresh disk before population or guest
   work; reused disks retain their contents. Each fresh disk is populated from
   its initial source, as the box user, immediately after its own
   mount, before deeper attachments. Then create missing generated-mount
   parents as the box user, without changing existing ownership, and only
   then attach generated configuration. A failed start rolls no disk
   back: a disk it created stays unfilled unless the guest reported ready,
   and a writable disk it claimed stays unclean. An ordinary
   directory population already created is retained; a symlink or non-directory
   anywhere along the generated path fails startup.
3. Runtime sockets use a checked private generation directory under the
   host ownership directory, independently of state-root length.
4. Run the box with no network interface and the socket carried in
   (Transport). PID 1 is `pinfold init`. On Linux each read-only mount
   reaches the guest as a read-only ext4 image written from the host
   directory at this start, so a host change after it never appears in
   the box. On macOS each mount, read-only or share, is a virtio-fs
   device, and the guest mounts a read-only one read-only. The box's
   `/tmp` scratch image (Always applied) is made new here.
5. `pinfold init` mounts the disks, then relays `127.0.0.1:3128` to the
   socket and reports ready (its exec service does the relay, exec and
   ready report). PID 1 makes each mount point without following a
   symlink: a symlink along its path, one the image holds or a box left
   on a disk, fails the start, and PID 1 creates nothing through it; admission does not
   inspect the image tree. Disks attach only here, at boot; nothing
   attaches or detaches one later. PID 1 then puts box work in Always
   applied's state. Before ready, the box copies the profile's missing
   home seeds as the box user.
6. `exec` work runs with `HTTPS_PROXY` and `http_proxy` set to
   `http://127.0.0.1:3128`, and `NO_PROXY` and `no_proxy` set to
   `localhost,127.0.0.1,::1`.
7. Sync and unmount the disks (init, after ending box work with the work
   cgroup's `cgroup.kill`; it trims each writable disk first),
   stop and remove the box, record the disks clean and release them, and
   delete the socket.

The box owner does steps 1–5, holds the proxy, and does step 7 on shutdown.
Public `box exec` and project commands are admitted only after steps 1–5
complete. Public `pinfold box up` ends on `down`, stdin EOF or SIGTERM.

An abnormal end leaves its claim in place, and pinfold recovers nothing
on its own: an owner's death, a failed start or teardown whose VM may
still hold an image. On macOS a VZ start or stop pinfold cannot confirm
ends the owner, so the VM ends with it and its claim stays. The claim
keeps its disks attached and their unclean marks, `box list` shows the
box `unclean` once its owner is gone, and a start of its name, a
project launch or a build on that cache is refused until the claim is
retired. Only `box prune`, `clean`, `box down NAME` and `pinfold stop`
retire a dead owner's claim, each once no VM holds an image the claim
records (Transport); while one does, they report it and keep the claim.
On macOS, retiring a dead owner's claim first waits until 5 s have
passed since the pruner first saw the owner dead, then tests its image
locks. On Linux a VMM killed with its owner keeps
its locks until its guest memory is torn down, so retirement waits for
it, up to 5 s per command. A detached project owner uses the same
lifecycle.

### Process interface

```
pinfold box up < spec.json        # prints ready, holds the box, ends with down
pinfold box exec BOX [--tty] -- argv…   # stdio through, exit code back
pinfold box stat BOX              # one JSON object of the box's memory, pids and OOM kills
pinfold box down BOX              # asks its owner to tear down; an absent box exits 0
pinfold box list --label KEY[=VALUE]…      # JSON lines; repeat --label to AND filters
pinfold box prune                 # remove boxes whose `up` is gone, print each removed
pinfold box inspect RUN           # one JSON object: a run's retained records
pinfold box events RUN [--limit N] [--after CURSOR] [--follow]   # one JSON object page, or JSON lines with --follow
pinfold disk list [--json]        # managed disks and their recorded origins
pinfold disk rm NAME|--all [--json] # unattached disks in this state root
pinfold disk export NAME DEST [--image IMAGE] [--json] # untrusted files into a new directory
pinfold image build NAME --containerfile PATH --context DIR [--label KEY=VALUE]… [--no-cache] [--json]
pinfold image rm NAME [--json]
```

`image build` builds a caller image (see Images). Build progress goes to stderr.
The default report names the resulting image. With `--json`, image operations
print the following records. A successful build exits 0:

```json
{"event":"built","image":NAME,"ref":"localhost/pinfold/image-<NAME>:<build>","latest":"localhost/pinfold/image-<NAME>:latest","id":ID,"labels":{…}}
```

`id` is the runnable OCI manifest SHA-256, the value a box's `ready` and
`list` report as `image.id`; the converter recipe and raw-root hash are
separate. `labels` is every label the build put on the
image. A failed build exits 1 with the last 40 lines of the builder's
build output, bounded to 64 KiB even for an unterminated line:

```json
{"event":"failed","image":NAME,"log":[LINE,…]}
```

A refusal before the build (a bad name or argument, a missing context or
Containerfile, a `dev.pinfold.` label, a missing runtime) exits 1 and
builds nothing; `image` is null when no name was given:

```json
{"event":"refused","image":NAME,"reason":"spec"|"runtime","detail":TEXT}
```

`image rm` (see Maintenance) exits 0 with removed and in-use ids;
a bad name is refused as `spec` like a build's:

```json
{"event":"removed","image":NAME,"ids":[ID,…],"in_use":[ID,…]}
```

On an absent box, `exec` exits 3 with `pinfold box exec: no box named ...`;
any other exit code is the command's. It exits 3 without running a caller
command until startup completes.

`stat` prints one JSON object with every key present:

```json
{"box":NAME,"oom_kills":N|null,"memory":{"current":BYTES|null,"peak":BYTES|null,"limit":BYTES},"pids":{"current":N|null,"limit":N|null}}
```

Every field but `memory.limit` comes from the guest kernel, through init,
and is null only when init cannot read that counter. `memory.limit` is
`memory` and is never null. `oom_kills` is
monotonic for the box's life; the caller keeps its own baseline. A
command the guest kernel OOM-kills exits 137 itself, and `oom_kills`
then rises. On an
absent box, `stat` exits 3 with `pinfold box stat: no box named ...`, like
`exec`.

`up` prints one `ready` line once the box accepts `exec`:

```json
{"event":"ready","box":NAME,"run_id":ID,"owner":PID,"labels":{…},"image":{"id":ID,"ref":REF},"egress_log":PATH|null}
```

`run_id` is the box's generation, the value of its `dev.pinfold.generation`
label: 64 lowercase hex characters, new at every `up`. It names the run's
records (Run records). `owner` is the `box up` process; `labels` is the box's full label set, as
its claim records them, image labels included. `image.id` is the image `up`
resolved `image` to; `image.ref` is the reference as the spec (or its
profile) gave it. `list` spells `ref` as the claim records it, so a
caller compares images by `id`. At `up`, the image's
`dev.pinfold.*` identity labels are copied onto the box, unless pinfold set
that label itself (a project box's `dev.pinfold.project`). `egress_log` is the
absolute path of the box's egress log (see Egress proxy), null without
`egress`.

The caller keeps `up`'s stdin open for the life of the box; closing it is
`down`. The stream ends with one `down` line after teardown:

```json
{"event":"down","box":NAME,"run_id":ID|null,"reason":REASON}
```

`REASON` is one of `stdin-closed`, `signal` (SIGTERM, SIGINT or an accepted
`box down` request), `audit-log` (an egress log append failed or would exceed
its cap, or the proxy stopped serving), or `exited` (the VM ended on its own;
`detail` carries the VMM's exit status on Linux, and on macOS `restarted`, `stopped` or `error`
(Transport)). `up` exits 0 for `stdin-closed` and
`signal`, and 1 for `exited` or `audit-log`; `box` is null when a signal ended `up` before
its spec parsed, and `run_id` is null when it ended `up` before `ready`.

When `up` refuses, it prints one JSON line instead of `ready` and exits 1:

```json
{"event":"refused","box":NAME,"reason":REASON,"detail":TEXT}
```

`REASON` is `spec`, `profile`, `runtime`, `image-missing`, `name-in-use`,
`login`, `disk-in-use`, `disk-unclean`, `runtime-path` or `limit` (see Disks);
`box` is the `name` of stdin's first JSON value when that is an object with
a string `name`, else null.
Early refusals create no box, box state, disk, seeds or extracted profile
resources. `disk-in-use`, `disk-unclean` and `limit` are decided after
the claim; they release it and leave no state. Failed-start cleanup
retires the claim and removes its state once no VM of it holds an image
(Transport); otherwise the claim, state and disks remain unclean
(Lifecycle). Fetched artifacts may already exist.
Stable coordination lock files may remain. `up` resolves `image` in the
local image catalog (Image preparation); `image-missing` means it could
not.

When `up` fails after it began creating, it ends as failed-start cleanup
above does, prints one
`failed` line instead of `ready` or `down`, and exits 1:

```json
{"event":"failed","box":NAME,"detail":TEXT}
```

Every `up` ends its stdout with exactly one of `refused`, `failed` or
`down`.
The box boots the image id `up` resolved, under a lease taken at
resolution, so a moved tag cannot change what runs. A
project start whose tag moves between the client's and the owner's
configuration check gets `config-changed` naming `image.id`; one whose tag
moves after the owner's check gets `owner-unavailable`.

`down` of an absent, empty or flag-like name other than `--help` and `-h`,
which print help, exits 0, prints nothing and
leaves any live box alone. `down` uses a host-only control socket and addresses
the observed generation. The owner acknowledges completion after teardown. `down` waits 40 seconds
for it, the unmount's 30 seconds plus ten. A timed-out request
fails without releasing ownership or removing a live owner's state.
Orphan removal and `prune` acquire the lifetime lock and recheck the
generation before removing anything; an old observation cannot remove a
replacement. Control sockets never enter boxes. The checked per-user lock
directory is `/private/tmp/pinfold-<uid>` on macOS and
`/tmp/pinfold-<uid>` on Linux. Persistent lock files are never unlinked.

`list` prints one JSON line per pinfold box whose labels match every `--label`.
A box is a claim that has claimed its disks (Lifecycle step 2); `list`
reads pinfold's own claims and whether each VM still runs, and asks no
runtime.
`--label KEY=VALUE` matches that value; `--label KEY` matches any value of
`KEY`; every box carries `dev.pinfold.owner`, so `--label dev.pinfold.owner`
lists them all. Each line carries the box's labels and its
image, then its `dev.pinfold.owner` pid (or null), whether its
generation owns the lifetime lock, its claim's RFC 3339 `created` time,
and `state`: `unclean` when its owner is gone (Lifecycle), else
`running` or `stopped`, whether its VM process still runs (Transport):

```json
{"name":NAME,"labels":{…},"image":{"id":ID,"ref":REF},"owner":PID,"owner_alive":true,"created":RFC3339,"state":"running"}
```

`prune` removes every pinfold box on the host whose `up` is gone and no
VM holds, reports on stderr each one a VM still holds, and prints one line
per removed box, nothing when there was none:

```json
{"event":"pruned","box":NAME,"owner":PID}
```

The box spec `up` reads from stdin:

```json
{
  "name": "job-3f2a…",
  "labels": { "dev.example.job": "…" },
  "profile": "builder",
  "image": "…",
  "mounts": [{ "host": "/…/fixtures", "guest": "/fixtures" }],
  "disks": [
    { "name": "job-3f2a-work", "guest": "/workspace", "size": "20G", "from": "/…/clone" },
    { "name": "job-3f2a-home", "guest": "/state" },
    { "name": "corpus", "guest": "/corpus", "readonly": true }
  ],
  "env": { "HOME": "/state/home", "GH_TOKEN": { "from": "GH_TOKEN" } },
  "egress": {
    "allow": ["api.github.com"],
    "routes": {
      "api.internal": "127.0.0.1:7777",
      "openrouter": {
        "to": "https://openrouter.ai",
        "headers": { "Authorization": { "from": "OPENROUTER_API_KEY", "prefix": "Bearer " } }
      }
    }
  },
  "cpus": 4,
  "memory": "8G"
}
```

- No `egress`: no way out at all.
- `env` is exact apart from the always-applied values below; nothing is inherited.
  An env name must match
  `[A-Za-z_][A-Za-z0-9_]*`; any other name is refused as `spec`, naming it.
  A literal holding NUL is refused as `spec`, naming only the variable.
  `{ "from": "NAME" }` reads the caller's value, and `{ "from":
  "op://VAULT/ITEM/FIELD" }` reads it from 1Password (below). A `from`
  name, here, in an injecting header or in a login route, that is empty
  or holds `=` or NUL is never read and is refused as `spec`, naming only
  its key. pinfold passes no guest environment value to the VMM as
  environment. A `from` value never reaches argv, the runtime's records or
  a file pinfold writes. A literal `HOME` is also
  the path that places generated mounts (login routes, below), so it appears in
  their mount arguments and the launch record, and a refusal of such a mount may name it;
  multiline values remain intact. The host tools pinfold runs are found on the
  host's `PATH`, never the spec's.
- A `from` value starting with `op://` is a 1Password reference, wherever
  `from` names a secret: an env entry, an injecting header, a claude,
  github or pi login route. A reference holds no control character (below 0x20, or
  0x7f) and is at most 1024 bytes; a malformed one, and an explicit null
  `from`, are refused as `spec`, naming only the key. Only the process
  that starts the box reads a reference, and only after every check that needs no value:
  `box up` after the spec (an env or header `from` included), profile, mount preparation,
  runtime, image and home-seed checks, just before it resolves login
  routes and claims the name; a starting project client after every
  launch check, just before it spawns the owner. It runs the first `op`
  on the host's `PATH`, with its own environment, as `op read
  --no-newline REFERENCE`, once per distinct reference, stdin null,
  stderr discarded, in its own process group; a cancelled launch starts
  no further `op`. The read has a 30-second deadline and stdout is
  bounded to 64 KiB; on the deadline, on cancellation or on a signal
  pinfold handles, the group is killed and `op` reaped. A SIGKILL of the
  launching process leaves `op` to end on its own. A failed read refuses the start as an unset `from` variable
  does (`spec` for an env entry or injecting header, `login` for a login
  route), naming the key, the reference and the cause: `op` not on PATH,
  its exit status or signal, the deadline, an empty value, more than 64
  KiB, or a value that is not UTF-8 or holds NUL. No message holds any of
  `op`'s output. A reference is not secret: it appears where a variable
  name does. Its value follows a variable's value rules, but never enters
  an environment on the host.
- A label key starting with `dev.pinfold.` is refused as `spec`, naming
  it: the namespace is pinfold's. So is a disk `name` starting with
  `pin-`: only a project creates such a disk (pi layer).
- `profile` applies the profile's `home/` (see Profiles), and its agent image
  (or `base`'s image `localhost/pinfold/profile-base:latest`, when it has
  no Containerfile) if `image` is absent; egress, env and resources come only
  from the spec.
- `PINFOLD_ALLOW` defaults to every host the box can reach by name,
  comma-separated: the allowlist the proxy applies (`egress.allow` and a
  github login route's redirect hosts), then the routed hosts; empty
  without egress. The spec's own env wins.
- Login routes alone generate read-only configuration: Claude at
  `/etc/claude-code/managed-settings.json`, Codex at `/etc/codex/config.toml`
  and Pi at `$HOME/.pi/agent/extensions/pinfold-login/index.ts`. A box
  with a routed host also gets its CA bundle (Egress proxy, Box trust).
  Each containing directory is one mount. Pi mounts only that named subdirectory; sibling
  extensions remain. Pi routes require an absolute plain `HOME` on a writable
  disk, including explicit images without profiles. Generated mount paths
  may not overlap each other or a caller mount, contain a disk destination,
  or sit below a read-only disk. Paths are compared after lexical normalization.

#### Mounts

- A mount's kind is `readonly` by default, or `share`. A share exposes an existing
  canonical host directory writable on macOS, `.git` included, as a
  virtio-fs device. Linux refuses a share
  as `spec` before maintenance, artifact preparation, credential resolution,
  claims or resource creation. A box writes to its disks, `/tmp` and share mounts.
  Read-only mounts show the host directory as of `up`; a later host change
  may or may not appear.
- Share sources must be plain directories. Admission resolves their host ancestors
  without following a final source symlink.
- A mount or disk whose destination lies below a share's destination,
  or on macOS below any mount's, refuses as `spec`, so PID 1 creates and
  follows nothing inside a live host tree.
- Share admission resolves the protected paths (Configuration) other than
  the project's own configuration files. A share source that contains or
  is contained by one refuses as `spec`, including targets of externally
  linked directories. These checks add no refusal for readonly mounts or
  disks.
- A guest `chown` changes nothing on the host; every file the box
  creates in a share is the host user's.
- macOS supplies Git an exact-path `safe.directory` exception for each
  share's guest root, never `safe.directory=*`. A share destination that Git
  would interpret as a pattern or otherwise not literally, including a
  trailing `/*`, refuses as `spec`.
- Mount hosts must resolve to existing directories (read-only mounts accept
  symlinks to directories); a host path that cannot be read or is not a directory is
  refused as `spec`, naming it. A mount or disk nested in another, other
  than below a share or a macOS mount (refused above), applies inside it whatever the
  spec's order; two at one lexical guest path, with
  `.` and `..` resolved, are refused as `spec` before preparation.
- A box attaches at most 13 disks and mounts, pinfold's own
  (`/tmp` and each generated configuration directory) included;
  more are refused as `spec`. pinfold also counts a VM's devices itself
  before it starts the VM, on both platforms.
- A disk `name` is validated like a profile name and is named once per
  spec. `size` is a whole number
  followed by `G`, at least `1G`, default `64G`; it caps a disk pinfold
  creates and is ignored for one that exists (`disk list` reports its
  size). A disk is created on first use, empty or filled from `from`.
- `from` is a host directory, checked like a mount host, read only when
  pinfold creates the disk and ignored afterward. Its tree is copied
  without following symlinks: directories and regular files with their
  permission bits, and symlinks as links. Other file types are skipped. A
  tree whose file sizes sum past the disk's `size` is refused as `limit`
  before anything is copied. `from` with `readonly` is refused as `spec`.
- A mount or disk guest path at or below `/proc`, `/sys` or `/dev`, after
  resolving `.` and `..`, is refused as `spec`, naming it: the guest
  kernel's filesystems hold the box's controls. So is one at or below
  `/tmp`, or at `/`, `/etc` or `/etc/resolv.conf`, which would hide or
  fill Always applied's `/tmp` or empty `/etc/resolv.conf`.
- A mount or disk path holding an ASCII control character is refused as
  `spec`, naming the path.

#### Other validation

- `memory` is a whole number followed by `M` or `G`, at least `256M`;
  anything else is refused as `spec`, naming it. So is a malformed `size`.
- `cpus` is a positive integer; anything else, floats included, is refused
  as `spec`, naming it.
- A string route value must be `host:port`, the port a number in
  1–65535; anything else is refused as `spec`, naming the route.
- A suffix entry `.X` in `egress.allow` is refused as `spec`, naming it,
  when X is a public suffix or has one below it (`.com`, `.github.io`,
  `.amazonaws.com`): anyone can get a name there. A `*.` or `!` rule
  counts as the name after it. The list is the Public Suffix List pinned
  in the repository. Exact names are not checked. A suffix entry with an
  `xn--` label is refused the same way: the list spells such suffixes in
  Unicode.
- An `egress.allow` entry ending in `.` is refused as `spec`, naming it.
- An unknown key at any level of the spec is refused as `spec`, naming the
  key; pinfold never applies a spec partially.

### Run records

A run is one `up` from `ready` to its end. Its records live in
`~/.local/state/pinfold/runs/<run_id>/`, outside the box's state dir, so
they outlast teardown. The directory is 0700 and its files 0600, created
without following symlinks.

The launch record is written once, atomically, after startup completes
(Lifecycle step 5) and immediately before `ready`. Failed-start
cleanup removes the run's directory:

```json
{"run_id":ID,"box":NAME,"time":RFC3339,"pinfold":VERSION,"runtime":{"name":"vz"|"firecracker","version":V},"image":{"id":ID,"ref":REF},"profile":NAME|null,"labels":{…},"mounts":[{"host":PATH,"guest":PATH,"kind":"readonly"|"share"}],"disks":[{"name":NAME,"guest":PATH,"readonly":BOOL}],"env":[NAME,…],"egress":{"allow":[…],"routes":{NAME:{"kind":"host-service"|"injecting"|"login","to":TARGET,"methods":[…],"paths":[…]}}}|null,"cpus":N,"memory":M}
```

`methods` and `paths` appear on a route entry only when set.

`runtime.version` is the pinned VMM artifacts' version (Pinned
artifacts) on Linux and the macOS version on macOS, where VZ ships with
the OS.

The record never holds an env value, a header name,
value or prefix, a login token, argv or command output. `env` lists the
names of the variables the box got, never their values: the declared ones,
pinfold's own default `PINFOLD_ALLOW`, a github login route's variables,
the three trust variables for a box with a routed host (Egress proxy)
and, for a project box, `PINFOLD_PROJECT` (pi layer).
Always-applied names and the Git configuration names a macOS share adds
are omitted unless the caller declared them. `routes` keys each name the proxy
serves: a routed host by its real name, so a github login route appears as
`github.com`, `api.github.com` and `uploads.github.com`, not its own name,
and a host two routes share is one entry. A route's `to` is its
`host:port`, or its origin and any path the proxy puts before each
request's. `allow` is the allowlist the proxy applied, a github login
route's redirect hosts included.
The record is what this run applied at start; a later change to config leaves it as it is.

The terminal record is written once, after teardown, before the owner
acknowledges `box down` and before `up` prints `down`:

```json
{"run_id":ID,"time":RFC3339,"reason":REASON,"detail":TEXT|null}
```

`reason` and `detail` are the `down` line's. A project owner records
`sessions-ended` with null detail after its last unkept lease ends. Session
argv, output and statuses are not retained. Owner death and orphan pruning
create no terminal record. A failed teardown attempt writes a separate
`teardown.json` with run id, time and reason `teardown-failed`; it does not
assert runtime removal or authorize disk recovery. `box inspect` includes
this record under `teardown` only when present, with the same record states.
No record write failure but an audit failure (Egress proxy) stops a running box. A launch record that cannot be
written fails the start with `failed`, naming it. A terminal record that
cannot be written is reported on stderr; `down`, its reason and the exit
code are unchanged. A run-record write never delays or alters an audit
append.

`inspect` prints:

```json
{"run_id":ID,"launch":{"state":STATE,"record":{…}|null},"terminal":{"state":STATE,"record":{…}|null},"egress_log":{"state":STATE,"path":PATH|null,"bytes":N|null}}
```

`events` prints the egress log's complete lines from `--after`'s position,
oldest first, at most `--limit` lines (1–100, default 100) and 64 KiB:

```json
{"run_id":ID,"state":STATE,"events":[{…},…],"next":CURSOR|null,"more":BOOL}
```

`next` is an opaque cursor after the last returned line; `more` is true
when complete lines remained past it at the read. A line that is not a JSON
object, or exceeds 64 KiB, appears in place as `{"unreadable":true}`. An
incomplete final line is not returned. With `--follow` (mutually exclusive
with `--limit`), `events` streams each complete line from `--after` as a
JSON line `{"next":CURSOR,"event":{…}}` until `terminal.json` appears, the
run's box is no longer live, or stdout closes. Unlike paged `events`, `--follow` errors instead of returning
`"state":"unavailable"` when the egress log cannot be read (and drains
once and exits if the launch record is absent).

`STATE` is `available`, `not-observed` (no terminal record: the run is live,
or its owner died without one), `not-applicable` (no egress), or
`unavailable` (unreadable, malformed, or over 64 KiB). Neither query
reports liveness; `list` does. Run records never enter a box.

Both queries take no lifetime lock, start no runtime client
and read only the run's directory, so they answer with no runtime and while
the runtime stalls. A RUN that is not 64 lowercase hex characters, a
`--limit` out of range, or a cursor from another run exits 1 before any
path is built. A run with no records exits 3 with `pinfold box inspect: no
run ...` (or `events`); it may never have existed or have been removed
(Maintenance).

### Always applied

- `/tmp` is a scratch image made new at each start (Lifecycle step 4): a
  sparse 64 GiB ext4 filesystem, owned by root, mode 1777 and empty, with
  no `lost+found`, before box work starts. Its host allocation grows to
  its peak use and is freed only with the box. It is mounted `nodev`. It
  is not a Disk (Disks): it has no name, claim, clean mark, `disk` command
  or run record entry. It is removed with the box's state directory;
  init does not unmount or trim it at step 7, and pinfold does not sync it. Image preparation's builder, converter and formatter VMs keep
  a tmpfs `/tmp`.
- All box work runs as the host uid:gid with an empty capability bounding
  set and `no_new_privs`.
- `NODE_USE_ENV_PROXY=1`.
- On macOS, shares add `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n` and
  `GIT_CONFIG_VALUE_n` for exact guest-root `safe.directory` entries,
  appended to the box's declared Git configuration.
- Both VMs have: no network device, so the guest has only loopback; the
  root disk and the guest's root filesystem read-only, and init
  on a read-only disk (Linux) or in an initramfs (macOS, Pinned
  artifacts); `vcpu_count` and memory from `cpus` and `memory`, or 4 and
  1G when the box spec omits them (a project box's spec always names
  both, from Configuration); no swap; the image's `Env` as defaults under
  the spec's `env`; an empty `/etc/resolv.conf`; an `/etc/hosts` naming
  only `localhost`; a memory balloon
  (Memory); on macOS, an entropy device, as every VZ VM has.
  Firecracker adds its own seccomp filters. The box owner runs it as the
  user in the VMM jail with a parent-death signal.
- The VM ends with its owner, so a box whose owner dies has no way out
  (fails closed): on Linux by that signal, on macOS because Apple's
  service stops a VM whose client has died (Transport).
- In the guest, PID 1 sets `no_new_privs` on itself first and
  `user.max_user_namespaces` to 0, and requires an effective value of 0
  before readiness; failing to set either, or an unreadable or nonzero
  value, fails startup. It forks the
  exec service as the host uid with every capability set empty, in a
  root-owned work cgroup that holds the pids cap and that box work cannot
  leave, and keeps only `CAP_SYS_ADMIN` and `CAP_SYS_TIME` itself. PID 1
  then only reaps, answers Lifecycle step 7's unmount, sets the clock
  (Time) and, on macOS, holds the memory stream; it handles no workload
  bytes. All
  agent boxes disable nested user namespaces; workloads requiring them are
  unsupported.
- PID 1 never powers the VM off. On macOS, after init answers the
  unmount, the owner stops the VM through VZ.
- pinfold puts no secret value in a kernel command line, a VM
  configuration, an image layer, a disk or a persisted request; what a
  guest process writes is its own. Explicit disk export may copy those
  user-requested bytes to a new host directory, never credentials forwarded
  by pinfold or diagnostic payloads. The spec's env reaches the guest only
  over the exec connection, after boot, and the exec service holds it in
  memory.

On macOS, read-only is the guest's mount flag; the controls above keep
box processes from removing or replacing the mount. VZ also shares the
directory read-only. Every process that looks
at a share runs as the host uid. Box work cannot list the exec service's
`/proc/<pid>/fd`.

Runtime command lines and VM configurations are built as data.

### Memory

`memory` is a box's ceiling. A running box returns freed guest memory to
the host. The return is best effort, not a limit: the guest may grow to
`memory` at any time. Each box VM carries a virtio memory balloon at
amount 0 that deflates when the guest would otherwise run out of memory.
Builder, converter and formatter VMs carry none.

- **Linux:** Firecracker's balloon with free page reporting on. The
  guest reports pages it has freed and the VMM releases them. Page cache
  is not free memory and is not reported. Reporting is a Firecracker
  developer preview. Revisit when a release changes its status or a
  fault in it is reported.
- **macOS:** VZ's traditional balloon, which has no reporting. The box
  owner shrinks it only under host memory pressure
  (`kern.memorystatus_vm_pressure_level`), from the MemAvailable, balloon
  size and memory PSI that PID 1 streams each second over the box's vsock
  (Transport). It deflates fully once host pressure has stayed normal for
  30 s, or when the guest's memory PSI shows pressure. Page cache alone
  triggers no shrink until the first full deflate; after it, the next
  pressure spell shrinks the guest back toward its use. The box's footprint
  may stay above the guest's use.

### Time

A box's wall clock follows the host's. From ready, the box owner sends
the host's wall clock to PID 1, each time in a new connection to PID 1's
port (Transport) with a 5 s deadline, and again 60 s after each send
ends. PID 1 steps the guest's `CLOCK_REALTIME` to it when the two differ
by more than 1 s. So while PID 1 answers, within 70 s of any host clock
change, a host sleep included, the guest's clock is within 1 s of the
host's, plus the request's latency. The owner stops sending before the
unmount. No guest process uses the network for time.

### VMM jail

On Linux the box owner builds each VMM's jail itself, with no privileged helper,
before it execs Firecracker:
- new user, mount, PID, network, IPC and UTS namespaces; only the host uid
  and gid map, each to itself;
- `pivot_root` into an empty tmpfs holding only the Firecracker binary,
  the guest kernel, the root and init disks, the box's disks, its `/tmp`
  image and the mounts' images (read-only binds, but for the box's
  writable disks and `/tmp` image),
  `/dev/kvm`, the vsock socket directory and the VM configuration file
  (Firecracker runs with `--no-api`); the old root is detached. Session and shutdown
  control sockets and the generation marker stay outside the VMM's allowed
  socket directory;
- a capability bounding set of zero, `no_new_privs`, and the user's
  supplementary groups, which reach nothing in the jail;
- a Landlock ruleset requiring ABI 5 or later. It handles every known access right through the running
  ABI, TCP and `/dev/kvm`'s ioctls included. Newer ABIs run normally; new rights
  stay unhandled. It allows only: read and execute on the binary; read on
  the kernel, the root and init disks, the mounts' images, the box's
  read-only disks and the configuration; read and write on the box's
  writable disks and `/tmp` image; read, write and ioctl on `/dev/kvm`; making
  and connecting to sockets (ABI 9's `RESOLVE_UNIX`), removing files and
  reading the directory in the vsock socket directory.

The VMM's standard descriptors are `/dev/null`. Its only other
descriptors from the owner are read-write ones on the images it
writes, which hold their locks (Transport).

### Process supervision

- Project commands use a TTY when stdin and stdout are both
  terminals; public `box exec --tty` can force one. Host `TERM` and
  `COLORTERM`, when present, override box defaults for that command.
  Host dimensions are sent only when stdout is a terminal and both values
  are nonzero. Redirected stdout sends no size and is not a setup failure.
  Raw mode on a real host terminal is established before dispatch and must
  succeed. Initial guest dimensions are applied once before CMD; a required
  guest terminal ioctl failure fails execution. Later host resizes reach
  the guest terminal while the command runs.
- Each project client owns its terminal and command transport. Only
  pinfold changes the caller's terminal, and it restores only what it
  changed, not after process-killing signals. Diagnostics are never written
  to a file. The detached owner uses `/` as its working directory and retains only
  configuration roots/selectors, referenced static sources and PATH needed
  by runtime and Git helpers.
  Framed streams bound queued data with
  consumption credits. Command input cannot block window changes or status.
  Non-TTY execution preserves separate
  byte streams. Closing a non-TTY output consumer closes that guest stream's
  pipe reader so its writer observes SIGPIPE.
  Private stdio copiers carry no owner authority, exit on client death, and
  are killed and reaped on cancellation.
- When a project client departs, its unprivileged guest helper sends TERM
  to that command's process group, then KILL two seconds later if it remains.
  A terminal departure first closes its PTY master, hanging up the guest terminal.
  Client signals, Leave after a signal, lease EOF and control connection loss
  are departures. A crossing's box command is a project command whose
  client is the crossing process itself, so it ends however the crossing
  ends: `git-remote-pinfold` treats Git closing the helper's input as
  SIGHUP, from before it waits for the project through box startup and
  the crossing, so a killed Git ends it. The guest helper watches connection loss independently of command
  I/O. Helper setup or relay failure also ends the command group and reaps its
  leader.
  The group comes from the helper's own child, never workload data.
  Other sessions, the helper and relay are untouched. Normal command completion
  leaves background children running, with output delivered for up to one second
  after the command exits. For `box exec` and project commands on both
  platforms, the caller gets the command's status when it exits, once its
  output ends or that second has passed. pinfold does not signal a process
  that survives the command's exit and still holds its output or terminal:
  its later output is discarded, and its guest relay ends when the last such
  descriptor closes. A process that leaves the command's process group,
  or for a terminal session ignores hangup after leaving it, may keep running.
  `pinfold stop` ends everything. TTY Ctrl-C and Ctrl-\ remain terminal input.
  Plain stdin EOF is not departure. Public `box exec` sends no signal on departure.
- Observed command exit codes pass through, including 125, 126 and 127;
  `128+n` for a command's signal death. A project setup failure before CMD
  starts, including cwd, terminal setup or executable lookup, uses 125.
  External box teardown or an accepted shutdown during startup uses 125
  when no command completion was observed. Host stop handling uses `128+n`
  only for a signal received by the pinfold process. An observed command status
  survives relay failure, cancellation, leave and teardown failure; the last
  two are reported on stderr and in the run record. A completed exec
  result is checked before a ready shutdown or signal. Terminal-restoration
  failure preserves an observed nonzero command status and changes observed
  success to 125.
- Every process started in a box through `exec` starts with `oom_score_adj`
  1000. Unprivileged work and its descendants may lower it to
  -999, but cannot obtain score-based OOM immunity through either
  `oom_score_adj` or the legacy `oom_adj` interface. The exec service
  remains protected at -1000.

## Transport

- **Firecracker:** the socket is the VM's vsock path for host port 3128,
  mode 0600 in a 0700 dir; a guest connection to CID 2 port 3128 reaches
  it. Exec, the clock requests (Time) and the unmount request run over
  the VM's own vsock socket, in the same directory. A guest restart ends
  the VMM; one that ends before a successful unmount reply ends the box
  as `exited`, detail its exit status.
- **VZ:** the proxy listens on the VM's vsock device for host port 3128,
  inside the pinfold process; no host socket file exists for it. Exec,
  the memory stream (Memory), the clock requests (Time) and the unmount
  request are connections the owner opens to guest listeners. The owner
  opens the memory stream before `ready`, and a start without it fails;
  it then holds the stream
  for the VM's life and writes a heartbeat on it at least every 100 ms,
  without blocking; init reads and discards each heartbeat. A guest
  restart raises no VZ callback; the stream ends at the next heartbeat. The
  owner handles VZ's state callbacks and the stream's end on one serial
  queue. A stop VZ reports that the owner did not request ends the box as
  `exited`, detail `stopped`. On a stream end before a successful unmount
  reply, the owner classifies by the VM's VZ state: stopped is `exited`,
  detail `stopped`; errored is `error`; running is a guest restart,
  `restarted`, and the owner then stops it. A VM that settles into none of
  these ends as `exited`, detail `error`. Either event the owner has handled
  before the boot handshake completes follows the `failed` contract
  (Process interface); a later one may instead be `exited` after `ready`.
- **Both:** an end classified before a successful unmount reply is the
  run's `down` reason and terminal record even during a requested stop;
  only an audit failure takes precedence, in the client's notification too
  and one during teardown included. The host listens for init's
  boot connection only until the box is ready, and closes that listener then. No other host port has a
  listener once the box is ready, so a guest connection to CID 2 on any
  other port is reset. pinfold's guest
  kernel has no vsock loopback, so only the host can connect to a guest
  listener. The host never half-closes an exec connection; stdin's end
  travels as a frame.

Socket directories are user-owned 0700. Sockets are created 0600. Bind,
validation, vsock connection and VMM mounting use retained directory or socket
descriptors; no final-component symlink is followed. The host socket parent
is root-owned and either sticky or not writable by other users. Unsafe paths
refuse as `runtime-path`. Socket paths must fit the platform address structure,
including suffixes and terminator.

Cleanup is authorized by the generation in a matching marker or in the
directory name, and a name it cannot verify is preserved. A directory is
renamed to a retiring name before unlinking. Cleanup checks socket type and
UID, regardless of mode, and sweeps inactive generation-authorized
directories without records. Once the runtime is removed and reaped, its
name-locked dead claim is retired. Before other generation resources are
deleted, confirmed runtime removal is recorded by marking the owner record
retiring; box and builder cleanup resume from that record even after the
state directory is gone. Pruning reports each failure and continues.

A VM process holds an exclusive `flock` on each image it writes, the
box's `/tmp` image included, for its whole life. On Linux the owner
opens each image read-write and locks it before it creates the VMM,
which inherits the locks; the owner closes its own copies right after.
A start whose image stays locked for 1 s fails, naming `disk-in-use`. On macOS the VM runs in its own process of Apple's
Virtualization service, not the owner's child, and that process takes
the same locks itself. A VM process is alive while any read-write image
its claim records refuses a nonblocking shared lock: a box's disks and
`/tmp` image, a build job's work disk, and the formatter's target disk,
which the claim records before the formatter starts. Liveness that cannot
be probed retires nothing.
Readiness inspects only its own claim and requires its VM alive.
Inventory reports per-box errors and lists a box it cannot probe as
running.
Inventory and measurement report bad records and continue. A resource decision
consults only claims that can reference that resource; recovery of other
verified-dead claims continues.

## Egress proxy

In the pinfold process, one per box, listening only on the box's vsock
(Transport). No network listener, no token: the box's own VM connection
identifies it.

- **CONNECT:** port 443 only, to an allowlisted host (exact name, or
  `.suffix` for the name and its subdomains) or a routed host. The
  ClientHello SNI must equal the CONNECT host. A routed host is always
  terminated (Interception), even when an allowlist entry, exact or
  `.suffix`, also names it; any other allowlisted host's tunnel is passed
  through unread.
- **Plain HTTP:** port 80 only, one request per connection, `Content-Length`
  or HTTP/1.1 `Transfer-Encoding: chunked` framing only. Chunked request
  bodies are decoded strictly and re-encoded cleanly upstream, discarding
  chunk extensions and trailers; a malformed or truncated chunked body
  aborts the exchange after headers were sent, closes the connection without
  a 400, and for a route logs `allowed` with a null status. HTTP/1.0
  `Transfer-Encoding`, other or duplicate transfer codings,
  `Transfer-Encoding` combined with `Content-Length`, ambiguous framing and
  bare LF get 400, as does any head the parser rejects, folded headers
  included; a CONNECT head is parsed the same way. Parsing also splits every
  `Connection` field on commas, trims SP and HTAB, ignores empty members and
  validates every remaining member as an HTTP token before hop-by-hop
  removal: malformed options get 400 `malformed request`, a nomination of
  `Content-Length` or `Transfer-Encoding` gets 400 `ambiguous framing`, and
  other nominated guest fields are removed ignoring ASCII case. `Expect` is
  never forwarded. On an HTTP/1.1 request, its
  fields form one comma-separated list, empty members ignored; when it
  has a member and each,
  trimmed of SP and HTAB and compared ignoring ASCII case, is
  `100-continue`, the proxy itself answers `100 Continue` once the request has passed every check above and below and
  the upstream is connected; any other `Expect` gets 417, reason
  `expectation unsupported`, before any other check of a parsed request.
  HTTP/1.0 `Expect` is ignored.
- **Refused:** IP literals, and names resolving to loopback, unspecified
  (`0/8`), private, link-local, CGNAT (`100.64/10`), benchmark
  (`198.18/15`), IETF protocol (`192.0.0/24`), multicast, reserved (`240/4`,
  with broadcast), site-local (`fec0::/10`) or NAT64 local-use
  (`64:ff9b:1::/48`) addresses. An IPv6 address that embeds an IPv4 one
  (IPv4-mapped, IPv4-compatible, NAT64 `64:ff9b::/96`, 6to4) is checked as
  that IPv4 address. Resolve once; dial the checked addresses in order,
  10 s per address and 30 s in all.
- **Routes:** names are unique ignoring ASCII case; a collision refuses
  `up` as `spec` before creation. A name or routed host that the box's
  `NO_PROXY` covers (`localhost` and its subdomains, `127.0.0.1`, `::1`) is
  refused as `spec`. A name maps to one host service, e.g.
  `api.internal → 127.0.0.1:7777`. Plain HTTP only, Host header rewritten,
  `Upgrade` dropped (no WebSocket). CONNECT to a route is refused. The host
  service authenticates its callers. An injecting route with an `http`
  target is served the same way, at its name.
- **Routed hosts:** an injecting route with an `https` target is served at
  that target's host, and a login route at its agent's hosts (below), by
  their real names on port 443; the route's name is only its label. An
  `https` target that is an IP address, ends in a dot or is on another
  port is refused as `spec`. A routed host needs no allowlist entry. Two routes may serve
  one host only with the same upstream, a trailing `/` aside, the same
  credential (the same
  header names, `from` sources and prefixes, or both the host's Codex
  login), and the same optional `methods` and `paths` scope; otherwise `spec`. A route label equal to a routed host,
  ignoring ASCII case, is refused as `spec`. Plain HTTP to a routed host
  is refused 403 `route`.
- **Interception:** at start, after routes resolve, the owner generates
  an ECDSA P-256 CA (`basicConstraints` critical, CA with path length 0)
  and one leaf naming every routed host, with its own P-256 key, valid
  from a day before start for 397 days. The CA key exists only until the
  leaf is signed; the leaf key is held in memory only. Neither key
  reaches a file, a record, argv or the box. The box-side TLS server
  offers ALPN `http/1.1` only. A handshake the box aborts, as a client
  that does not trust the CA does, is logged `closed` with reason
  `tls handshake`. After the handshake the proxy reads one origin-form
  request (any other form, or a fragment, is an empty 400 `malformed
  request`) and serves it under
  the route rules: Host regenerated from the target, `Upgrade` dropped,
  framing, `Connection` and `Expect` as for plain HTTP, `Connection: close` upstream and
  one request per connection.
- **Box trust:** a box with a routed host gets `/etc/ssl/certs/ca-certificates.crt`
  replaced, read-only, by the image's own file at that path followed by
  the box CA. Box images are Debian-based with the `ca-certificates`
  package installed: where the image has no regular file there, reached
  without a link, the start fails, its `failed` detail naming the file. The box gets `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS` and `REQUESTS_CA_BUNDLE`
  naming it. PID 1 writes it into the root's overlay before the
  root turns read-only. The rest of `/etc/ssl/certs` is the image's. A caller mount or
  disk at or above that path, or a caller env entry naming one of the
  three variables, is refused as `spec`. A box with no routed host gets
  none of this and no CA. Stacks that read that file or those variables
  trust the CA; Java's own keystore is untouched, so Java fails at routed
  hosts.
- **Injecting routes:** a route whose value is `{ "to": ORIGIN, "headers":
  { NAME: { "from": VAR, "prefix": "…" } } }`, with optional non-empty
  `methods` (uppercase HTTP method tokens) and `paths` (canonical path
  prefixes starting with `/`, without `%`, `;`, `\`, `//`, trailing `/`
  except `/`, `.`, or `..`); an empty `methods` or `paths` array is refused
  as `spec`. When `methods` is set, any request whose method is unlisted is
  refused 403 `route scope` before credential lookup or dialing, and
  `X-HTTP-Method-Override`, `X-HTTP-Method` and `X-Method-Override` are
  stripped from forwarded requests. When `paths` is set, any request whose
  request path (before any `base_path` is prepended) contains `//`, `\`, `;`, control characters, `.` or `..` segments,
  or percent-encoded `/`, `\`, `.`, `;`, or control characters, or whose
  path does not match an allowed prefix on a segment boundary (`/v1` matches
  `/v1` and `/v1/...`, not `/v10`), is refused 403 `route scope` before
  credential lookup or dialing (an invalid percent escape gets 400
  `malformed request`), and `X-Original-URL` and `X-Rewrite-URL` are
  stripped from forwarded requests. `to` is an `http://` or
  `https://` origin. The box sends `http://<route>/path` for an `http`
  target and `https://<to's host>/path` for an `https` one; the proxy dials `to`, over TLS for `https` with SNI and the certificate
  checked against the host's roots, sets `Host` to `to`'s authority, and
  sets each named header to `prefix` plus `$VAR`, replacing any the box
  sent under that name. `$VAR` is read once per start, from the
  environment of the process that starts the box: `box up`'s own, or a
  project box's starting client (Configuration); a missing variable
  refuses the start. An `https`
  target is resolved and checked like an allowlisted host; an `http` target
  is a host service. The value never reaches argv, the box, the spec or
  the log. Header names that frame the request (`Host`,
  `Content-Length`, `Expect`, hop-by-hop) are refused.
- **Login routes:** a route whose value is `{ "login": AGENT }` carries
  a login for that agent; pinfold owns the origin, its routed hosts and
  named authentication channels. A spec has at most one login route per
  agent, or for Pi one per Pi provider; otherwise `spec`. An optional `to`
  replaces the upstream the proxy dials, checked like an injecting route's
  target but on any port; the box still reaches the agent's own hosts on
  443. Routes generate native configuration
  for the whole box. Agent precedence remains in force: Claude's managed env
  overrides user settings and inherited env; Codex's user config, supported
  project settings and explicit options override its system layer. Project-local
  `model_provider` is ignored.

  Every login route applies these rules. Validation precedes credential
  refresh, DNS resolution and an upstream connection:

  - Remove every occurrence of `Authorization`, `X-Api-Key`, `Api-Key`,
    `X-Goog-Api-Key`, `X-Auth-Token`, `X-Access-Token`,
    `ChatGPT-Account-ID`, `OpenAI-Organization`, `OpenAI-Project`, `Cookie`
    and `Cookie2`, and every header whose name begins `Proxy-`, ignoring
    ASCII case. Drop whole fields, including comma-separated values.
  - `Host` is regenerated and trusted authentication is appended after
    `Connection`-nominated and credential header removal, so a `Connection`
    nomination cannot suppress it.
  - Split the raw query on `&` and `;`, then each field at its first `=`,
    including fields without `=`. Strictly percent-decode names once,
    map `+` to space, compare ignoring ASCII case and treating `_` as `-`.
    Refuse these names with 403, reason `login credential query`: `key`,
    `api_key`, `api-key`, `apikey`, `x-api-key`, `access_token`,
    `refresh_token`, `id_token`, `auth_token`, `bearer_token`, `token`,
    `client_secret`, `authorization`, `chatgpt-account-id`,
    `openai-organization` and `openai-project`. Validate percent escapes
    throughout the query; any invalid escape returns 400, reason
    `malformed request`. Preserve accepted query bytes exactly. Do not
    recursively decode or inspect bodies. Optional `methods` and `paths`
    apply as for injecting routes, except `github` refuses `paths` as
    `spec`.

  Only the trusted authentication fields below are appended. Guest and
  host credentials are never merged. Refusal reasons contain no query
  text, header values or helper output.

  - `claude`: `{ "login": "claude", "from": VAR }`, where `$VAR` is a
    `claude setup-token` token read like an injecting route's.
    The route goes to `https://api.anthropic.com` with `Authorization:
    Bearer`. It is served at `api.anthropic.com`. Claude's managed settings set a
    placeholder `CLAUDE_CODE_OAUTH_TOKEN` and blank `ANTHROPIC_API_KEY`.
  - `github`: `{ "login": "github", "from": VAR }`, where `$VAR` is a
    GitHub token read like an injecting route's. The route
    is served at three hosts: `github.com` with `Authorization: Basic` and
    standard base64, padded, of `x-access-token:` and `$VAR` (Git smart
    HTTP); `api.github.com` (REST and GraphQL) and `uploads.github.com`
    (release uploads) with `Authorization: Bearer`. A `to` names one origin
    serving Git at its root, the API under `/api/v3` and uploads under
    `/api/uploads`, so `api.github.com/PATH` goes to `TO/api/v3/PATH` (a
    test-fixture convention). The route also allows exactly
    `release-assets.githubusercontent.com` and `codeload.github.com`, the
    signed redirect targets of `gh release download`, passed through
    without a credential. The box's environment gets `GH_TOKEN` set to a
    placeholder, and `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n` and
    `GIT_CONFIG_VALUE_n` setting `url.https://github.com/.insteadOf` to
    `git@github.com:`; no file is mounted. A caller env
    entry naming any of these variables is refused as `spec`, naming it.
    `gh run download` is not supported.
  - `codex`: `{ "login": "codex" }` uses the host's own Codex login, in
    whatever store Codex keeps it. The proxy gets the access token from
    the pinned host helper (Pinned artifacts): `codex-app-server` with the
    built-in `openai` provider forced and `up`'s environment, sent
    `initialize` and `getAuthStatus { includeToken: true }` on stdio. Codex
    refreshes and writes its own store; pinfold never reads it, and holds
    the token in memory only. The token's JWT must carry a future `exp`
    and an account id; the route goes to `https://chatgpt.com` with
    `Authorization: Bearer` and `ChatGPT-Account-ID`. Within 5 minutes of
    `exp`, the proxy asks the helper again under one host-wide lock, at
    most once a minute per box; a request on a lapsed token is refused and
    logged `login lapsed`. An ask that encounters the held login lock prints
    `login-busy` once on stderr before waiting. Lock acquisition and helper
    exchange share a 30-second deadline. The helper runs in a process group of
    its own; the exchange's end, cancellation included, kills that group and
    reaps the helper. Helper
    stdout is bounded to 256 KiB total and 64 KiB per line; helper errors
    never include its output. The route is served at `chatgpt.com`. The
    box gets `/etc/codex/config.toml`, mounted read-only, selecting a
    custom provider with `base_url =
    "https://chatgpt.com/backend-api/codex"`, `wire_api = "responses"`,
    `requires_openai_auth = false` and `supports_websockets = false`.
  - `pi`: `{ "login": "pi", "provider": P, "from": VAR }`, where P is
    `openrouter`, `anthropic`, `openai` or `anthropic-subscription` and
    `$VAR` is that provider's API key, or for `anthropic-subscription` a
    `claude setup-token` token, read like an injecting
    route's; or `{ "login": "pi", "provider": "openai-codex" }`, which
    uses the host's Codex login as a `codex` login route does. With a `codex`
    route in the same box, both share one token and one refresh: the
    helper is asked once at start. A missing or other
    P, `from` with `openai-codex`, or two routes for one pi provider
    (`anthropic` and `anthropic-subscription` are both pi's `anthropic`)
    is refused as `spec`, and so is `provider` on any other login
    route.

    Each is served at its origin's host.

    | P | pi provider | Origin | Header set |
    |---|---|---|---|
    | `openrouter` | `openrouter` | `https://openrouter.ai` | `Authorization: Bearer $VAR` |
    | `openai` | `openai` | `https://api.openai.com` | `Authorization: Bearer $VAR` |
    | `anthropic` | `anthropic` | `https://api.anthropic.com` | `X-Api-Key: $VAR` |
    | `anthropic-subscription` | `anthropic` | `https://api.anthropic.com` | `Authorization: Bearer $VAR` |
    | `openai-codex` | `openai-codex` | `https://chatgpt.com` | `Authorization: Bearer` and `ChatGPT-Account-ID` from the host login |

    Remaining headers, including `anthropic-version` and `anthropic-beta`
    unless nominated by `Connection`, pass unchanged. Every path under
    the origin is forwarded and responses stream as received. These rules cover only the named authentication channels,
    not arbitrary upstream authentication conventions.
    Pi's autoload extension gives each routed provider a placeholder key
    and its own origin's built-in base URL, which keeps pi's built-in
    models; openai-codex's key is an unsigned JWT with a placeholder
    account id. The extension holds no secret and
    needs no `-e` argument. A stored `/login` credential still wins in Pi;
    the route replaces its token, and Pi's refresh bypasses the route.
    Generated file contents never enter the home disk.
  - `up` refuses a login it cannot use (no token, an empty or unset
    `from` variable, a failed `op` read, or not a usable JWT) as `login`,
    naming the agent.
- **Limits:** a connection cap and a header timeout. A tunnel is idle, and
  closed, only when neither direction has carried bytes for 5 minutes;
  its log line names `idle timeout`.
  A write blocked for 5 minutes closes the connection even when the other
  direction has activity; its line names `write timeout` unless either
  direction ended idle, which names `idle timeout`. A fatal relay error
  closes both directions.
- **Log:** one JSON line per decision in the run's egress log, an
  intercepted request's under its routed host's real name, at
  `~/.local/state/pinfold/runs/<run_id>/egress.jsonl`, so a reused name
  starts an empty log. It names the decision's UTC
  time (RFC 3339 to the second), the host, the decision and its reason. A
  route request's line also names the method, the request path without its
  query, and the upstream's status (null when no status line arrived; up to
  8 interim `1xx` response blocks other than `101` are held until the final
  status line arrives and skipped for the logged status). No header value is
  ever written.
  A refusal's reason is one in the table below, where a refused
  address's class is one of `loopback`, `unspecified`, `private`,
  `link-local`, `cgnat`, `benchmark`, `ietf-protocol`, `multicast`,
  `reserved`, `site-local`, `nat64 local-use`.
  Each box's log is capped at 128 MiB. A complete encoded JSON line,
  including its newline, that would exceed the cap writes nothing. A line
  that fits exactly is appended. There is no rotation or truncation.
  An append failure, cap exhaustion or the proxy's serving ending on its
  own stops the box with `audit-log`.
  Either can prevent recording a request already forwarded to its upstream;
  teardown follows the owner notification.
- **Refusal responses:** every response the proxy sends for a refusal,
  plain HTTP, CONNECT or a request inside an intercepted connection, at
  any status, names the reason its log line
  records, the same string. It carries `Proxy-Status: pinfold;
  error=TOKEN; details="REASON"` (RFC 9209), TOKEN from the table below.
  The header is always sent. A `text/plain` body is sent only
  when the request parsed (a CONNECT whose target splits at its last `:`
  into a non-empty host and a port, valid or not, or a plain HTTP or
  intercepted head that passed the checks above) and its method is not
  `HEAD`. It says
  the pinfold sandbox refused the request, gives the reason, and says
  allowed hosts and routes are set on the host. A refused parsed `HEAD`
  has no body and no `Content-Length`. Every refusal before the request
  parsed, including `connection cap` and a 400 from parsing the head or
  the CONNECT target, has `Content-Length: 0` and no body. Neither holds
  anything from the request. Refusals that
  get no response (`header timeout`, the ClientHello checks), the empty
  502 for an upstream that cannot be reached, and responses relayed from
  an upstream are unchanged.

| Refusal reason | `Proxy-Status` error |
|---|---|
| `not allowlisted`, `route`, `route scope`, `port not allowed`, `login lapsed`, `login credential query` | `http_request_denied` |
| `ip literal`, a refused address's class | `destination_ip_prohibited` |
| `malformed request`, `ambiguous framing`, `expectation unsupported` | `http_request_error` |
| `resolve failed` | `dns_error` |
| `connection cap` | `proxy_internal_response` |
| `header timeout`, `sni missing`, `sni mismatch`, `malformed clienthello` | no response |

## Images

An image is a toolchain. A project selects an explicit
`image`, otherwise the project's Containerfile, otherwise the profile's
Containerfile, otherwise `base`'s (Profiles). A selected recipe's image
launches as its agent image (Agent stage); an explicit image launches as
it is. An explicit image and project Containerfile together refuse
as `image-source-conflict` after layering. An explicit image overrides the
profile recipe. No source refuses as `image-source-missing`; an empty image
refuses as `image-invalid`, before state is created.
Explicit images resolve locally. A project launch (`-- CMD` or `start`)
checks local image availability before recording project state, and never
pulls or imports an image itself; a confirmed managed build can pull its recipe's external base.

- When starting a new box with interactive I/O (Configuration),
  `pinfold -- CMD`, and `pinfold start` right after its first-run setup,
  offer to build a missing managed image. Confirmation
  runs `pinfold build` in the project, its home step (pi layer) included
  and its stdout discarded, and retries admission with the original argv.
  Declining exits 125. A failed build exits without running CMD. A missing explicit image names
  the image and requires local preparation. Without interactive I/O a missing
  managed image refuses and names `pinfold build`.
  `pinfold build` builds the selected recipe and its agent image, and
  prints the agent image's ref. An explicit image refuses as
  `image-no-recipe`.
  `pinfold build --profile NAME` explicitly builds that profile's image
  (Profiles) and its agent image, or refuses as `image-no-recipe` when neither it nor
  `base` has a Containerfile. It runs no home step and refuses `--home`.
- A profile or project build gets an empty context: the Containerfile
  alone, and a profile's `share/` files (Profiles). Other files come in by `ADD --checksum` or from the profile image.
  Recipe steps use the layer cache. Managed `build --no-cache` forces
  every recipe in it to run in full. Launch never installs agents. A managed build
  first rebuilds each image beneath it that has a recipe, in order:
  `base`, then the selected profile, then the project, and last the
  agent stage on the selected one, when it has an agent recipe.
  Each image's publication is a separate operation: a failed build may leave
  successfully rebuilt images beneath it published. Stderr names each
  image as its build starts; those named before the failed one are the
  ones left published.
- A build's identity is its unique tag, never an image label. Every
  build is tagged `<repo>:<build>` and moves the stable `<repo>:latest` to
  it. A caller build whose layers and labels are unchanged returns the
  existing image, also under another name.
- Every build sets `dev.pinfold.profile`, `dev.pinfold.project` and
  `dev.pinfold.base`; a label not its own is empty:

  | Build | Repo | `profile` | `project` | `base` |
  |---|---|---|---|---|
  | profile | `localhost/pinfold/profile-<name>` | `<name>` | | `base`'s image id; empty for `base` itself |
  | project | `localhost/pinfold/project-<id>`, the project's state id | | `<id>` | the selected profile's image id, or `base`'s when the profile has no recipe; empty when neither has one |
  | agent | `localhost/pinfold/agents-<stem>`, `<stem>` the image beneath's repo after `localhost/pinfold/` | that image's | that image's | that image's id |
  | caller | `localhost/pinfold/image-<NAME>` | | | |

- A profile build's stable ref is what a project Containerfile `FROM`s
  and what `doctor` compares against.
- A caller image is built by `pinfold image build NAME` from a context
  directory the caller vouches for, as it vouches for its mounts: no
  project and no project configuration. The Containerfile may lie outside
  the context. NAME is validated like a profile name. A box spec's `image` names
  either tag.
  It carries the
  caller's `--label`s, none of which may start with `dev.pinfold.`.
- Profile, project and agent images record their recipe's SHA-256 as
  `dev.pinfold.containerfile-sha256`: that of the Containerfile the build
  runs, the recipe's with the steps pinfold appends, or for a profile
  with `share/` files, that of it and those files together. Before a project-command launch, and in doctor,
  changed or unrecorded recipe inputs produce an `image-outdated`
  hint naming `pinfold build`. A launch checks each image beneath the
  agent image the same way, even before it is rebuilt. An image whose
  recorded base is not the id of the image it now builds on, or that
  records a base when there is none, also names `image-outdated`. Explicit
  images get no recipe freshness hints. Hints never refuse the launch.
  Home settings are not image inputs.

### Agent stage

The agent stage installs the agents on a selected recipe's image, as a
build of its own: its own job, deadline and publication. It is the last
build of every managed build whose selected profile has an agent recipe.
Its recipe is the selected profile's own `agents/Containerfile`
(Profiles). There is no fallback: without that file there is no agent
stage, the selected recipe's image launches as it is, and wherever this
spec names the agent image it names that image.

The agent build gets an empty context, the recipe alone, and two build
arguments: `PINFOLD_BASE`, the unique ref of the image beneath, which the
recipe's last stage builds `FROM`; and `PINFOLD_AGENT_RESOLVE`, new on
every build. pinfold does not read the `FROM`, and records the image
beneath as the base whatever it names. A stage that declares
`PINFOLD_AGENT_RESOLVE` reruns on every build; the others use the layer
cache.

pinfold's agent recipe resolves pi, Claude and Codex's stable releases in an
isolated resolver stage that writes only versions and their integrity
metadata. Installation uses that file and reruns when its resolved
versions change; a missing required asset fails it. Both stages build on
a public base image of the recipe's own, so their cache is shared by
every image beneath. The last stage copies the installed agents onto the
image beneath and puts them on PATH, with no RUN step.

### Image preparation

This is a separate internal role, never a box-spec option. Always
applied and outer VMM confinement (the jail and seccomp on Linux, Apple's
sandboxed service on macOS), parent lifetime and vsock controls stay exact. The trusted guest service stays root with capability bound
`0xa82425fb` (mount included) and `no_new_privs`. RUN uses pinned BuildKit's
ordinary OCI capabilities without SYS_ADMIN; user namespaces and insecure
entitlements are disabled. There is no NIC or direct route.

Only the pinned immutable bootstrap, this binary's init (a read-only disk on
Linux, an initramfs on macOS), host-written
read-only inputs and owned writable storage attach. No host bind, agent home,
host auth, registry credential, agent disk or unrelated device enters any
role, except as the formatter's rules below state. A builder exclusively owns one version-keyed cache,
a 24 GiB disk that also holds the build's OCI export. When the builder
starts, BuildKit's garbage collection trims the cache to 8 GiB.
A build that ends abnormally leaves its claim (Lifecycle): the next build
on that cache root is refused `builder-in-use` until `clean` or `box
prune` retires it. A converter gets a
fresh work disk and never attaches that cache. A job stops and reaps its VMM
before releasing ownership. On macOS, where the VM process is not the
owner's child, the owner stops the VM through VZ once it has the job's
final output frame, without waiting for the guest to close the
connection, and waits for VZ's stopped state instead of reaping. A job VM
keeps its boot listener for its life: a second boot connection before the
owner's stop is a guest restart, and the owner stops the VM and fails the
job. Job init on
macOS sends its terminal frame only after a successful sync and unmount
of every writable disk, then waits for the owner to stop the VM rather
than exiting. Unclean work discards the derivable cache, and
completed images survive its removal. A failed recipe keeps the cache only
after clean teardown, sync and VMM reaping.

Daemon and RUN reach the network only through the build's own proxy, the
Egress proxy's code with no allowlist, routes or log: it lets out any name,
under every other rule there (ports, SNI, framing, and the refused
addresses with their stable reasons). Only a build starts it; no box spec
or configuration selects it. An image build writes no run record. No credential
value enters argv or a file.

On macOS a third role, the formatter, makes the ext4 images Disks
lists. It runs only pinfold's init and the builder root's `mkfs.ext4`,
with no workload. It has no network device, no proxy and no egress, and
uses the converter's teardown. Its attachments are exactly the builder root read-only and one new
empty disk, its only writable attachment, which it formats; that disk
may be an agent disk. Its entropy device is a device, not an
attachment. A host tree reaches it only as an image
preparation input (the builder's context and selected bases, the
converter's OCI layout), and only as the copy stream that fills a disk
from `from`, over a vsock connection the owner opens;
no host bind or virtio-fs input attaches. Init formats the disk, mounts
it, removes the empty `lost+found`, writes such an input's stream onto
it, refusing an entry below a symlink the stream made, then syncs and unmounts it before its terminal frame. On both platforms only the host
writes the builder's selected-bases backing; on macOS it copies the formatter's
image into it as opaque bytes.

Caller context and local image metadata are frozen. The builder guest uses
pinned BuildKit's native Dockerfile frontend; `#syntax` cannot select another.
The host leases and validates every local image identity the build consults and
supplies its OCI context; metadata lookup closes before RUN. The selected job and
source policy are on a read-only device of their own, attached blank at boot.
The host writes it in place at its fixed size, then syncs and closes its writers
and authorizes use; only then does init open it, drop its block cache and mount
it read-only.
A deleted identity
fails preparation and is never retargeted. A source policy refuses
managed-image registry fallback and pins discovered external image digests for
the build pass; those digests are internal metadata, not an attestation of
provenance. The base image dependency is frozen to the identity recorded in
`dev.pinfold.base`; a changed or missing dependency is `image-base-changed`.

Guest output is untrusted. The host never extracts a guest archive or reads or
mounts a guest-writable disk (it may read the formatter's output, above), ignores all guest path, owner and link metadata,
and validates sizes, hashes, media, `linux/amd64` (Linux) or `linux/arm64` (macOS) config, expected labels and
the complete local descriptor graph. Each output frame declares only a size, and for a blob its name; the
host hashes every byte it receives, checks a blob against its name and
records its own hash of the raw root. No external
descriptor URL or unreferenced object is admitted. Exactly one direct runnable manifest is admitted;
attachments, attestation manifests, nested indexes and unsupported media are
refused.

The converter has a 24 GiB work disk. A completed raw root is at most 8 GiB. An
admitted image's aggregate OCI payload is at most 4 GiB; selected local-base
payloads together are at most 4 GiB. Caller context keeps its separate 512 MiB
bound. Snapshot accounting includes filesystem allocation and directory
overhead. The converter receives only the host's validated read-only OCI
layout, has no egress, and flattens with pinned BuildKit and the guest's tar and
mkfs.ext4. Both job VMs use the build claim's generation socket
directory (Lifecycle step 3); on Linux the proxy's socket name is removed
from it before the converter starts, so nothing in the converter's jail can
reach the proxy. The converter runs no inherited image trigger and leaves the original OCI
configuration unchanged. Ownership, modes, links, whiteouts, capabilities and
ACL metadata must survive. The host receives the raw root as opaque bounded
hashed bytes and reuses only a completed representation whose manifest,
converter recipe, and verified raw-root size and hash match. The recipe is
one hash of the builder bootstrap and VMM pins and the converter's code.

Immutable OCI objects and the completed root are published before one atomic
catalog generation that carries the unique ref and `latest` together. The
catalog rename commits the build. Before it, failure, truncation, deadline or
interruption changes neither ref. After it, late stop, durability or
cleanup errors do not change the successful outcome; durability and cleanup
problems are reported. Running-image and build-input leases prevent removal
through concurrent clean, rm or publication. Starting a prepared image reads
only the catalog and the completed root and config, and works with the builder
absent; start checks that the root is a regular file of the recorded size,
while publication and build reuse verify its SHA-256. On macOS a start that
formats a new disk, or the first `/tmp` template, also needs the pinned
builder root (Disks). A missing or wrong-sized root requires a rebuild; a
damaged root detected at build reuse is reconverted; partial roots are never
reusable.

The cache is `$XDG_CACHE_HOME/pinfold/images/`: `catalog.json` maps refs to
immutable manifests and records labels, config environment, resolved image
inputs and completed root derivation. There is no registry or resident
daemon.

## Pinned artifacts

Image agents report their own versions (Agent stage). The host Codex
authentication helper is the only agent pin. It never enters a box.

Artifact and update downloads share a bounded HTTPS-only downloader.
It ignores curl configuration, rejects HTTP redirects, caps artifact
transfers at 512 MiB and 5 minutes, and checks SHA-256 before installation.
Cancellation kills and reaps the transfer before startup cleanup.

`crates/pinfold/host-helper.toml`, embedded at build time, pins the Codex
host helper, `codex-app-server`: its version and assets per host `os-arch`
(`darwin-arm64`, `linux-x64`). The verified installer puts it in
`~/.cache/pinfold/artifacts/codex/<version>/host-<os-arch>/` on the first
`up` with a codex or pi `openai-codex` login route. A missing recorded file reinstalls it. A checksum mismatch fails the login.

`crates/pinfold/vmm.toml` pins the guest kernel for `linux-x64` and
`darwin-arm64`, and Firecracker for `linux-x64`, each checked against its
pinned digest. The guest kernel is pinfold's own build of a pinned
kernel.org stable release, verified against kernel.org's signature,
without vsock loopback and with its config at `/proc/config.gz`;
`guest-kernel/` builds it. The arm64 kernel adds virtio-fs for shares. Both use
the verified installer, into
`~/.cache/pinfold/artifacts/vmm/<version>/<os-arch>/`, where `<version>`
names the kernel's and, on Linux, Firecracker's, on the first `up`.

`builder-root/` builds the bootstrap for each host `os-arch` (`linux-x64`,
`darwin-arm64`; the guest matches the host's architecture; see its README),
with a pinned e2fsprogs; the tar.gz holds only the 512 MiB read-only ext4
root.
`crates/pinfold/builder.toml` embeds the published archive URL and reviewed
archive, raw-root and recipe identities. Pinfold acquires the archive over HTTPS
into install staging. The offline archive cache
is `~/.cache/pinfold/artifacts/builder/<archive-sha256>/`; when present, its
archive is copied into that staging area instead. Either way the archive
is bounded to its pinned size. Acquisition,
verification and installation share one cancellable 300-second deadline.
Installation verifies the staged archive's pinned size and SHA-256 before
streaming only `root.ext4` and atomically publishing
the complete `<os-arch>/` install. The raw-root size and SHA-256 are verified
before publication and before use (once per build transaction or
standalone formatter run); a mismatch fails with `builder-integrity`.

The init is not an artifact: it always comes from the CLI's own build
(Code). A Linux CLI writes its own executable into a read-only init
disk. The macOS CLI writes its embedded aarch64 init to the cache once,
as `/init` in an initramfs, and boots every VM from it through
VZ's Linux boot loader. A macOS VM has no init disk, so its root disk is
its first block device.

## Profiles

```
~/.config/pinfold/profiles/<name>/
  pinfold.toml    config defaults (Configuration)
  Containerfile   optional image recipe
  home/           seeds for $HOME, and the home step's data
  share/          built into its image at /opt/pinfold/profile
  agents/         optional agent recipe, agents/Containerfile (Agent stage)
  home.sh         optional home script (pi layer, Home step)
```

- `base` and `default` are built into the binary from `profile/`.
  `base` is the toolchain beneath every profile: Debian, the box user
  and shell setup, with no agents, agent seeds or allowlist. `default`
  builds on it and adds the agents' home seeds, its `share/` (Pi's
  `operating-context.ts` extension), `agents/Containerfile` and the
  agents' hosts as its `allow` (`profile/default/pinfold.toml`). A
  project that names no profile gets
  `default`. A user profile with the same name replaces the whole
  built-in; a user `base` is also what every other profile builds on.
- A profile is complete: its `pinfold.toml`, `home/`, `share/`,
  `agents/` and `home.sh` are its own, and nothing of `base`'s or another profile's
  applies with them, except `base`'s image for a profile without a
  Containerfile (below).
- Every profile but `base` builds on `base`. Its Containerfile
  `FROM`s `base`'s stable ref; pinfold does not read the `FROM`, and
  builds `base` beneath it and records it as its base whatever the
  `FROM` names. A profile without a Containerfile uses `base`'s image,
  its `/opt/pinfold/profile` included, and has no agent stage. A
  profile with a Containerfile when `base` has none refuses as `profile`.
- A profile's `share/` files, bytes and executable bit, are the last step
  of its image's build: they replace whatever `/opt/pinfold/profile` held
  in the image it builds on, so a built profile without `share/` has it
  empty. A profile with `share/` files and no
  Containerfile refuses as `profile`, and so does one with
  `agents/Containerfile` and no Containerfile. A spec's own `image`
  carries no profile share.
- `pinfold profile new` writes a copy of `default`, its
  `agents/Containerfile` and any `home.sh` included, or of the profile named by `--from`.
- `pinfold profile` (or `profile list`) lists every profile and, in a
  configured project, marks the selected one.
- A profile with no recipe, when `base` has none either, needs an
  explicit image or, for project commands, a project recipe.
  Without either, core refuses as `profile`, with `image-source-missing`.
- `home/` needs `$HOME` on a writable disk, with no mount between them and
  no share where a seed (Terms) would land, or the start is refused.
- `default` seeds missing-only home
  defaults and instructions (`.pi/agent/APPEND_SYSTEM.md`,
  `.claude/CLAUDE.md`, `.codex/AGENTS.md`); instructions are guidance and
  enforce nothing. It also seeds `~/.claude.json` with Claude's
  onboarding and auto-mode nudge done and `/work` trusted. Route-generated system files contain
  authentication configuration only.

## Disks

A disk is an ext4 image at
`~/.local/state/pinfold/disks/<name>.ext4`, mode 0600, created by
pinfold. The next `up` naming a disk pinfold created whose box never came
ready treats it as absent: it removes it and creates it again. Before
`ready` the guest syncs each new disk's copy. pinfold then fsyncs the
disk's image, so a disk whose box came ready holds its whole `from` after
a host power loss. On macOS every VZ disk, in box and job VMs, attaches
in VZ's cached caching mode, and each writable disk
in its full synchronization mode, so a guest flush reaches stable storage. A disk has no
labels and no owner beyond its attachments. A disk, its file, its
attachments and its records belong to one state root; another root
naming the same disk gets its own. Free extents of at least
one MiB inside a disk are returned to the host by the next stop pinfold
requests: the VMM (Firecracker, VZ) offers discard on each writable drive, and init's
trim at step 7 punches holes in that disk's own image, which the VMM
already writes. Init opens each writable disk's root at mount, so a root
the box makes private is still trimmed. What the trim does not reach, like a failed
trim, stays allocated and does not fail the stop. A box that ends
otherwise returns nothing until a later requested stop.

pinfold makes ext4 with `mkfs.ext4`. The converter formats the raw
root in its guest on both platforms. Linux formats every other image on
the host. macOS formats in the formatter VM (Image preparation): a new
disk, whatever its `size`, when it is created; the `/tmp` template; the
24 GiB build work-disk template; and image preparation's input disks. Each
macOS start's `/tmp` is an APFS clone of that 64 GiB template, kept in the
state root, in the generation's state directory. Each empty 24 GiB build
cache or converter work disk is an APFS clone of the 24 GiB work-disk
template kept in the builder cache directory (formatted once per builder
identity when absent, or formatted directly when the cache root is not on
APFS).

- **Attachment:** at `up`, after the claim. One box may attach a disk writable; while it does,
  another `up` naming that disk is refused as `disk-in-use`. Boxes may
  share a disk read-only while none attaches it writable. Attachments are
  recorded under the box's claim and count until confirmed runtime removal
  and published retirement, or removal of that claim. A readable claim pins
  only its named disks, regardless of VMM liveness. A wholly unreadable claim
  refuses deletion or attachment of any existing managed disk. Attachment refuses as
  `disk-in-use`, naming the bad record. Starts using only new disks and
  measurement continue.
  A preparation error, the macOS formatter's included, is cleaned up as a
  failed `up` is (Process interface). Preparation stderr retains only its
  latest 64 KiB in memory and is escaped when reported.
- **Clean:** a writable attachment records the disk unclean. A stop
  pinfold requests of a running box (step 7) records each disk clean once
  init's unmount reply reports success, not failure, and the VM's exit is
  confirmed (on macOS, VZ's stopped state). A
  disk whose writable box ended on its own, or whose owner died, stays
  unclean: a read-only attachment is refused as `disk-unclean` until a
  writable one, which recovers the disk, ends with `down`.

### Crossing

A disk's `from` copies host files in once, when pinfold creates the
disk; the pi layer's disks name none. Otherwise data crosses only as git
branches and tags, through a disk project's Git remote (Git), against a live box and run in it as the box user, as a project command in the project root. Neither
direction touches a working tree.

- **Push** bundles the host refs Git names and fetches them in the box,
  branches into the box repository's `refs/remotes/host/*` and tags into
  its `refs/tags/*`, in one transaction. The box merges or rebases them
  itself. Host data is trusted in this direction. When an unforced tag
  already exists in the box at another object, the box changes nothing
  and exits with a dedicated code, which fails every ref of the push with
  that reason; `--force` or `+` replaces the tag. When
  the box path has no `.git`, the push first runs `git init` there, with
  the host repository's object format, and checks nothing out; HEAD
  names Git's default branch, unborn, and `git switch -c BRANCH
  host/BRANCH` in the box checks a branch out. Two such pushes may both
  run it: a second `git init` on an existing repository leaves its refs
  and objects, and HEAD stays unborn. The push reads nothing from the box but its exit status, and prints
  none of the box's text; Git's push plan reads the checked listing
  (Git).
- **Fetch** has the box bundle its repository's branches and tags, less
  what the host's `refs/remotes/NAME/*` already hold, where NAME is the
  remote; an annotated tag's object is bundled every time. The box first
  lists its branches and its tags that peel to a commit, whose names are
  printable ASCII and that are not symbolic refs: lines of at most
  4096 bytes, each `OID refs/heads/BRANCH` or `OID refs/tags/TAG` with a
  full object id of the host repository's width (40 hex digits for
  SHA-1, 64 for SHA-256), then an empty line. More than 4096 listed refs,
  or one listed twice, fail the fetch. Every listed branch name must pass
  `git check-ref-format` under `refs/remotes/NAME/` before git sees it; a
  new tag name that fails it as itself is left out. The bundle's heads
  are branches and tags the listing names, each at its listed object; any
  other head fails. Symbolic tags and other refs stay in the box; a
  symbolic branch is listed at the commit it resolves to. A nested annotated tag is listed only where the box's
  Git peels `%(*objecttype)` fully (2.43 does not). A bundle past 4 GiB is refused as `limit`, and the
  box's command is killed. On the host, pinfold runs `git bundle verify`,
  `git index-pack --fsck-objects` of the bundle's pack, a connectivity
  check of every object that pack carries, a partial clone's promised
  objects excepted,
  and `git fetch` of the bundle, all in a
  quarantine object directory inside the repository's, where a partial
  clone's lazy fetches land too; a filtered bundle fails. That fetch names no destination and
  runs with `--no-prune --no-prune-tags --no-tags`, so it writes and
  deletes no ref whatever the user's configuration. Every listed branch
  names a commit, never another object type: a bundle head the box's
  pack carries itself (not a base `--fix-thin` added from the host),
  which the quarantined fetch checked connected, or one
  `refs/remotes/NAME/*` already reaches. A listed tag names such a
  commit, or an annotated tag object that is a bundle head the box's pack
  carries and that peels on the host, read through the quarantine, to
  such a commit. An object the host holds otherwise is never the box's to
  name. A bundle head that fails fails the fetch; a tag outside the
  bundle that fails is left out. A fetch never changes or deletes a host
  tag, but through a command-line refspec that maps a ref to another tag
  name (threat model); a host tag that is itself a symbolic ref to a
  `refs/remotes/NAME/*` ref follows that ref, and a host tag listed back
  under a branch's name makes the short name in `git fetch box NAME`
  select the tag. A host tag whose name is not UTF-8 could not be
  listed back as itself, so the fetch refuses as `spec`. A box tag whose
  name matches a host tag's ignoring ASCII case is left out, as loose refs
  are files on a file system that may fold case, and so is a non-ASCII
  one. While any host tag's name is non-ASCII, no box tag is listed, as
  Unicode normalization could match an ASCII name to it. Every host tag
  is listed back at its own id, so
  neither `--force`, a `+refs/tags/*` refspec nor pruning
  (`fetch.pruneTags`, `--prune-tags`, `--prune --tags`) finds a host tag
  to move or delete. A left-out tag's objects may still enter the object
  store, unreferenced, with the rest of the bundle. Each new annotated tag is listed with its peeled commit, so
  Git follows tags as from any remote. A bundle carries
  no hook or config, and nothing is checked out. Only refs that pass
  every check reach Git, and the quarantine's packs move into the
  repository only when Git asks for their objects, one fetch at a time per
  object store, and a partial move is undone. A rejected bundle leaves the repository's objects and refs as
  they were. pinfold removes the quarantine and its bundle file as the
  helper exits, and sweeps those a dead helper left. Fetch has no deadline or
  memory bound: a box can stall it, or load the host, with a bundle slow
  to write or costly to index, until the caller kills it; a kill before
  Git writes changes no ref. The repository's own hooks and config are
  the user's and apply as to any fetch.

`disk` prints human-readable output by default. `list` shows each disk's
allocated storage, capacity, clean state, attachments and recorded full
origin path. A project's disks, named by its id, show its canonical
root, read from its project state. Caller-created disks, and a disk
whose project state is gone, show no origin. Paths are descriptive,
never deletion authority. Human sizes
use B, KiB, MiB and GiB as appropriate.

A trailing `--json` selects structured output. `disk list --json` prints
one line per disk, with exact byte counts:

```json
{"name":NAME,"size":BYTES,"allocated":BYTES,"attached":[{"box":NAME,"readonly":BOOL}],"clean":BOOL}
```

`disk rm NAME` removes a disk no box attaches, and exits 0 for an absent
one; an attached disk is refused as `disk-in-use`, exit 1. `rm --all`
snapshots the managed disks in this state root and attempts each ordinary
removal. Attached disks stay intact; failures do not stop other removals,
and any failure makes the command exit 1. Disks created after the snapshot
are outside that pass. Removal is not atomic across disks.
With `--json`, removal prints:

```json
{"event":"removed","disk":NAME,"existed":BOOL}
{"event":"refused","disk":NAME,"reason":"disk-in-use"|"spec","detail":TEXT}
```

`disk export NAME DEST [--image IMAGE]` copies a stopped disk's files into
a new host directory. The user explicitly requests these untrusted bytes;
this is the exception to the no-secret-file rule for exported file contents,
not for argv, diagnostics or forwarded credentials. It uses only IMAGE
(default `localhost/pinfold/profile-base:latest`), no profile,
egress, host environment or host destination mount. A missing image is not
built or pulled automatically. The supplied init sends files from a read-only
attachment. Existing, filled, clean and unattached are checked under the
disk claim lock; missing/unfilled, attached and unclean disks refuse as
`disk-missing`, `disk-in-use` and `disk-unclean` respectively.

The host validates at most 65536 entries, 4096 bytes per path or symlink
target, 16 MiB of path/target metadata and 64 GiB of file contents in total
and per file. The transfer has a 300-second deadline after box startup.
Invalid framing, truncation, duplicate paths, ancestor or host-name collisions,
special files and traversal fail. Symlinks are copied as links, never followed.
An inaccessible, root-owned top-level `lost+found` is formatter housekeeping:
export preserves that directory as empty, not its recovery contents. A
user-owned namesake is exported normally.
Files become 644 or 755 according to their executable bit, directories 755;
ownership and special metadata do not cross. Private staging is removed on
catchable failure; a hard kill may leave private staging, never a partial
DEST. After successful transfer and teardown, publication must not replace
any existing DEST. An existing DEST, a symlink included, is refused with
exit 1 and `destination-exists` on stderr. The destination root is 700.
Export does not repair an unclean disk or change Pi's branch crossing.

Success exits 0. With `--json` the line is:
`{"event":"exported","disk":NAME,"destination":DEST}`.

## Updates

`pinfold update --check` reports whether a newer stable GitHub release is
available. `pinfold update` downloads its host binary and `SHA256SUMS`,
verifies the binary, then atomically replaces the resolved executable.
Command symlinks stay intact. Failed verification or installation leaves
the installed binary intact. Releases are from `adamaltmejd/pinfold` over
HTTPS. Neither command needs a runtime or runs maintenance. No downgrade,
automatic installation or privilege escalation. An executable under
Cargo's `target/.../debug` or `target/.../release` is not replaced.

Working host commands hold a shared lock on their executable for their
lifetime. Installation requires an exclusive lock and refuses as
`update-busy` while another working command is active, including across
XDG state roots. A process whose
executable was replaced before it acquired the lock must be rerun.
Checksum failures name `checksum-mismatch`; development builds name
`development-build`.

Before interactive `pinfold -- CMD` launches, with stdin, stdout and stderr all
terminals, pinfold checks at most once per 24 hours and prints an update
notice on stderr. The request has a one-second total timeout. Failed
checks are silent and count toward the interval. Top-level help and version,
development builds and noninteractive commands do not check.
Each such launch also compares all bundled profiles with their last
observed fingerprint. Changes print `bundled-profiles-changed` once,
independently of the network interval. No history means a silent baseline;
self-update records a missing baseline before replacement. Saved project
settings and user profiles are preserved. `PINFOLD_NO_UPDATE_CHECK`
turns off both the update check and the `bundled-profiles-changed` notice.

## Maintenance

pinfold only removes what it created: its images and boxes carry `dev.pinfold.*` labels,
and its state lives under its own dirs. Each project's state records its
checkout path and last run.

Automatic, never prompting:
- After a build: keep only the newest build per repository (a profile's,
  a project's, an agent image's or a caller image name's), ordered by
  their tags. Remove older builds' tags; an image goes with its last tag,
  and its dangling layers with it. An image a box still uses keeps its
  last tag, and pins only itself; which boxes use an image is read from
  every box claim, a dead owner's included. A caller build
  in the last hour stays, so the ref its `built` line named still comes
  up; past the hour the newest-build rule applies.
- At most once a day, at the start of a working command (except the deferred
  cases below, and not `--version`, `--help`, `doctor`, `config`, `profile`, `profile list`, `update`, `apparmor-profile`, `box list`, `box down`, `box inspect`, `box events`, `box prune`, `clean`, `stop`, the private owner entrypoint or `init`): prune leftover sockets no claim names,
  artifact `<name>/<version>` directories no pin names (`init/` aside),
  builds older than each repository's newest (the after-build rule, applied
  even when no build follows), and inactive runs' records (below).
  `box up` runs this pass after admission, before startup preparation; an
  admission refusal runs no pass. Project commands defer it until their
  session lease has ended.
  `start` runs it after keep is committed, without a client lease.
  The Git remote helper defers it until the running owner’s mount decision
  and the configuration's loading and protected-path check. A refusal
  before then, a share refusal included, runs no pass. Signal handlers are installed before this deferred maintenance.

A run is inactive when its generation owns no lifetime lock. An inactive
run's directory goes when its newest file is older than 14 days; then,
while inactive runs together exceed 128 MiB, the oldest goes first, so
the quota can remove an egress log before 14 days. A live run's records
are never removed or truncated.

`pinfold image rm NAME` retires a caller image name: it removes every tag
of NAME, whatever its age, and no other name's.

`pinfold clean` lists sizes, then removes:
- everything automatic, now, and every dead owner's claim as `box prune`
  does
- the unused build cache (remove only an exclusively claimed idle owned
  builder cache), and each image directory in pinfold's `images/` store
  that the catalog does not name and no image lease holds
- every tag of a profile, project or agent image whose source is gone
  (an agent image's is the image beneath's), as
  `image rm` removes a caller name's, the in-use rule included: a
  profile with no directory under the configuration root and no built-in
  of its name; a project with no directory under the state root's
  `projects/`, one this `clean --idle` removed included. Sources are
  judged under the invoking roots. A project's go under its exclusive
  ownership, with its state's absence checked again. A project built but
  never run has no state, so its images go too. This is never automatic.
- with `--idle AGE` (a whole number followed by `s`, `m`, `h` or `d`), state and disks of the current folder's project
  (the id it resolves to, as project commands resolve it and check its
  mount) if it has not run for that long; with `--idle AGE
  --all-projects`, of every such project. A project's disks are those
  `disk list` gives it as origin. Neither removes a project with a live
  box (one whose owner holds its generation's lifetime lock) or with a
  dead box clean failed to remove. Where project commands would refuse
  the folder (outside a project, a linked worktree of a disk project), or
  for a folder with no project state, `--idle` removes no project and
  says so in one line. The listing names each project it removes by its
  recorded checkout. A project's disks go before its state; a disk a box
  attaches, or one clean fails to remove, is kept with its project's
  state, and clean says so; only a failure exits nonzero.
  `--all-projects` without `--idle` is a usage error. Neither is ever automatic.

It then measures again and reports what it freed: how much the listed
categories shrank, in total and per category. Image bytes are not among
them.

A project's configuration is the user's; nothing removes it. A project
whose checkout is gone or moved keeps its state and disks;
`clean` lists them, and they go only with `--idle AGE --all-projects` or `disk rm`.
Other disks go only by `disk rm`; a project home's caches are inside its
disk and not cleaned.

`--dry-run` only lists, and lists what the same flags would remove. Run records are a category of their own. `doctor` shows disk use per category and suggests
`clean --dry-run` above 20 GiB. `doctor` runs no maintenance and changes no pinfold
state or artifacts. It reports allocated backing-file bytes without
booting or reading a cache filesystem; catalog inspection needs no runtime.
Failed preflight reports each missing host requirement's token
(Runtimes); on Linux each independently of the others.

A launch holds shared project ownership before recording its run, through
box teardown. Deleting project state or caches requires exclusive project
ownership and fresh eligibility checks while holding it. A cleanup
measurement does not authorize a later deletion.

The detached owner's box holds shared project-maintenance ownership
through teardown, including while kept without clients, so cleanup skips
its project; a completed teardown releases it before the owner removes its
locator or acknowledges teardown. The owner holds shared executable
ownership until it exits.

## pi layer

- **Command:** `pinfold -- CMD` runs the complete literal argv in the image,
  empty arguments and `--help` included. No shell or implicit agent is added.
- **State:** a project has host state under
  `~/.local/state/pinfold/projects/<id>/` and a persistent
  `pin-<id>-home` disk at `/home/pinfold`, `<id>` its project id (Terms).
  A disk project also has its project disk (Terms), `pin-<id>-project`. Agent
  settings, sessions and caches sit at their default paths in the home disk.
- **Home step:** the selected profile's `home.sh` and the project's
  (Configuration) install into the home disk. Only `pinfold build` of a
  project runs them, after its images, whose ref it has printed; starts
  never do, though the build a start offers is that build (Images). With neither script, nothing runs and no box starts.
  Otherwise the step runs when `--home` is given or its hash
  differs from the one recorded in the project's state after the last
  successful step on this home disk. The hash is a SHA-256 over each
  script's presence, length and bytes, the profile's first, then each of
  the profile's `home/` files in path order: its path's length and
  path, its executable bit, its length and bytes. A home disk
  pinfold creates after a record has none. A changed image alone does not
  run it. The step holds launch ownership, so no project box starts
  during it. If the project box is running, the step is skipped: stderr
  gets one `home-skipped` line naming `pinfold stop` and a new build,
  and `build` exits 0, or 1 under `--home`. Otherwise it records the
  project in its state as a start does and removes the hash record. A
  transient box then starts on the agent image's unique tag: the project
  box less its project mount, folders, routes, configured `env` and
  `PINFOLD_ENV_*`, so its egress is the project's allowlist alone. It
  copies missing seeds as a start does. pinfold then copies each of the
  profile's `home/` files to `/tmp/pinfold-profile-home/` at its path
  there, with its bytes and executable bit (mode 0755 or 0644), for
  the scripts to read; with no `home/` files the directory is absent.
  Then each script, the
  profile's first, runs under `/bin/sh` as the box user in `$HOME`,
  stdin empty, its output on `build`'s stderr. A script that exits
  non-zero, a failed copy, or the box's end, ends the step: stderr gets one
  `home-failed` line naming the script or `home/` file and its status or the box's
  reason, and `build` exits 1. A copy fails when the box's `/tmp` is
  full or the file's path is not UTF-8. The hash is recorded only once every
  script succeeded and the box stopped cleanly (Disks). pinfold does not
  know what the scripts do; they must be safe to rerun.
- **Project mount:** a share appears at the canonical host project path,
  exposes host files directly and creates no project disk or `/work`. A project
  disk is created empty and is reused across owners. Other repositories in
  `/work` are the box's own clones: no crossing guards them, and they reach
  their remotes through egress like any box process. Export, `disk rm` and `clean --idle`
  take every folder in `/work`. A renamed or moved project has new disks
  (Terms), so nothing keyed by the old guest path, an agent's memory included, follows
  it. Git metadata directories and operational discovery errors never
  become non-Git projects. Independent nested repositories retain their own
  project discovery. The project's folders (Configuration)
  appear at their guest paths.
- **Git metadata:** For a share, pinfold reads Git metadata as data and never
  executes Git on the host. Main-root and linked-worktree topology, including
  `gitdir:` files and `commondir` in directory-form repositories, uses bounded,
  no-follow, descriptor-relative reads as the host uid. Pointers outside the
  main root’s `.git` refuse. Disk projects retain host-Git verification.
  The box stages and commits in the shared `.git` with ordinary Git.
  `pinfold -- CMD` on a share prints `git-optional-locks` and a one-line
  reason on stderr unless the caller's `GIT_OPTIONAL_LOCKS` is exactly `0`.
  Disk projects and
  `pinfold start` omit this warning.
- **Lifetime:** one detached owner serves a canonical project host-wide,
  independently of HOME and XDG roots. A session ends when its command returns
  or its client disconnects. A departed session's command group is asked to
  stop (Process supervision), even while a keep request or crossing lease
  retains the box.
  Two share sessions use one generation, one share and one home disk.
  With no session, crossing lease or keep request, the owner closes admission
  and tears down the box. Bootstrap death or a final departure racing a
  join, keep or stop never admits two writable generations.
- **Startup:** after bootstrap validation, claim a fresh box name and publish
  control before runtime checks and image leasing. Existing name records,
  state or shutdown endpoints refuse.
- **Keep/stop:** `pinfold start` keeps the project box past its last session.
  Repeated matching starts succeed. For a share, start commits keep without
  executing a command. On success `start` prints one stderr line,
  `pinfold start: started` or `pinfold start: already running`, before any
  Rex lines. `pinfold stop` targets the observed
  generation and succeeds only after
  teardown or confirmed absence, printing on stderr `pinfold stop: stopped`
  or `pinfold stop: no box running here`, then any other running project
  boxes by name and host path and how to stop one. `pinfold stop NAME`
  targets the running project box whose project name or id (Terms) is
  NAME, without project discovery. An unknown NAME, or one two running
  projects share, is refused (exit 125), naming the running candidates.
  Wherever two running projects share a name, each is shown by its id.
  Listing and lookup read owners' locators and name locks only, and never
  start or select a box. For a share, it revokes that box’s filesystem
  access; existing edits remain. It neither commits nor rolls back files and
  cannot stop host processes already executing box-written content. Stop from the recorded main root remains
  possible without configuration, including a hostile Git marker acquired
  during the run. It never stops a replacement. A silent owner
  has a ten-second control deadline; timeout leaves ownership intact.
  The last client and stop wait for acknowledged, owner-bounded teardown, not
  the control deadline, and remain signal-cancellable. Teardown failure is reported as
  `teardown-failed` on stderr and in the run record.
- **Rex (macOS):** `pinfold start` asks its owner for a Rex relay when
  `REX_BLOCK` is set and stdin, stdout and stderr are terminals. The relay is
  set up only when `rex` runs in the box (`rex --autostart=false version`
  succeeds) and the Rex app's Remote Control preference (`defaults read
  com.superlogical.rex rex.client.remoteControl`) reads `0`, both before and
  after the owner starts `rex server run` in the box on a fixed guest socket,
  with `REX_SERVER` naming that socket so `rex` in its panes reaches it.
  The owner then binds `<host directory>/<project id>.rex`, a host-only 0600
  socket outside the generation directory, and carries each connection to the
  guest server through its own exec of `pinfold init rex-dial`. `start` waits up
  to 30 seconds for the answer and prints on stderr two lines: one asking to add
  the address in the Rex app under Add Remote Host, then `unix://PATH` alone.
  Repeated and concurrent starts share one server exec and one socket. Remote Control on or unreadable
  at either read sets up nothing, closes a relay already up, and prints one
  `rex-remote-control` line. A failed setup prints one `rex-relay-failed`
  line. Without `rex` in the box, outside Rex or without terminals, `start`
  prints nothing more. The relay closes and its socket is removed before
  teardown. Owner death ends every connection and leaves a socket that
  refuses connections, which the next owner or `stop` removes. The relay
  never starts or selects a box. pinfold never drives the Rex app. What the relay exposes is
  in the threat model.
- **Admission:** joining and keeping never change running policy or
  credentials. Different host roots or effective startup configuration refuse
  as `config-changed`, naming differing fields. On a known profile mismatch
  the diagnostic identifies the running profile, the requested profile and
  its source, and how to retry. Other values and fingerprints are omitted.
  Comparison uses the owner's in-memory startup snapshot, not its launch record.
  Compare host roots, profile selection, image source/reference/resolved
  identity, resources, mount definitions, ordered allow entries,
  complete route declarations and sources, static referenced values, and
  environment names, literals and the values their `from` variables hold,
  so a client whose `from` variable holds another value refuses as
  `config-changed` (`env.values`). A 1Password reference compares as
  written (`env.names`, `routes.declarations`), never its value. An absent
  value and an empty one differ; a route declaration compares as parsed,
  so an omitted `headers` or `prefix` equals an empty one. Command
  metadata, refreshed Codex tokens, recipe freshness, and seed/shared-file
  contents are excluded. The host roots are the config, state and cache
  roots and HOME, each canonicalized, and `CODEX_HOME` as set, which
  selects the Codex login the helper reads.
  HEAD, refs, index contents and mtimes are excluded too. For a share, the owner also checks the root `.git`
  marker without following it, on every Probe and immediately before every
  Join or Keep grant: a marker that appeared, disappeared or is not a plain
  directory refuses as `config-changed` (`repository`) while that owner
  lives. After stop, the next owner treats the folder by its current marker.
  A project admission frame is at most 16 MiB. Malformed, unsupported or
  oversized private messages fail as `session-protocol`; their contents are
  never reported. An owner whose box start is refused as `spec` or
  `login` passes the reason token and detail of `up`'s `refused` line to
  the client, which prints both and exits 125; any other refusal's detail
  can carry a tool's output, so it passes the token alone, which the
  client prints with a fixed sentence.
  Unavailable ownership refuses as `owner-unavailable`;
  a control deadline expires as `owner-timeout`.
- **Working directory:** commands start at the canonical invoking directory's path
  relative to the project root, below the guest project root. On a project
  disk, trusted init first creates a missing `/work/<name>` as the box
  user, following no link. Trusted
  init opens the guest project root and walks the relative cwd by directory
  descriptors without following any symlink component, then enters that
  descriptor. An escape, missing directory or any symlink component,
  including a symlink within the project, fails setup. An execute-only
  directory on that walk works. A non-UTF-8 path in
  a project box spec or configuration
  report is refused as `path-not-utf8`, naming its field.
- **Environment:** the core's proxy variables, `PINFOLD_ALLOW`,
  `PINFOLD_PROJECT` (the project's guest path, unless `env` sets it), the
  configured `env` and `PINFOLD_ENV_*` (Configuration). Cwd, terminal metadata and the optional Herdr label are
  per-command execution metadata, carried through private transport, never
  environment-setting argv. They are applied after the restored box environment.
- **Auth:** a subscription or API key through login routes (Egress proxy),
  kept on the host; else OAuth `/login` once per project, or the environment.
  A profile's login routes provide reusable host auth unless the project's
  configuration or environment replaces `routes`.
- **herdr:** no herdr socket. The TTY passes through. Each project command sets `HERDR_AGENT` to its exact first argv
  word, including a path, overriding a forwarded value.
- **After a run:** when the box ends for a reason other than
  `sessions-ended` or `signal` (an `audit-log` stop, the box's init exiting),
  `pinfold -- CMD` prints that reason and `pinfold box inspect <run_id>` on
  stderr after teardown. An interrupted crossing reports the same reason
  and generation, and the helper fails. Stop accepted during startup reports
  `stopped`. CMD owns stdout; diagnostics use stderr.
  A share has no disk attachment, unfilled marker or clean/unclean
  state. Its home retains managed-disk claims and recovery rules. Owner discovery requires no project disk; liveness
  that cannot be probed preserves ownership and prevents replacement.

### Git

This section applies only to disk projects. Shares have no project
crossing. The Git remote refuses a share as
`share-no-crossing` before acquiring a crossing lease or starting a
transient box. Before marker discovery, crossing asks recorded
share owners whose roots cover the invoking folder. A locator mount hint
selects these requests; the live owner decides. Disk ancestors neither select
the crossing root nor grant a lease for this check. Other crossing uses normal
repository discovery; linked worktrees beneath a disk project refuse. Host
roots are checked before a share owner refuses. A running share owner refuses
crossing regardless of box-written Git markers or a configuration file that now
selects disk. On macOS, a running disk owner retains disk crossing and disk path
validation when the file now selects share. On Linux, a share configuration is
invalid and refuses on every path, including crossing against a running
disk owner. With no owner, configuration selects the mount kind.

The project disk holds the box's own repository at the guest project root,
once the box creates or clones one there or a push creates it (Crossing). Only the host's branches and tags enter
it from the host: no host `.git` content, config, hook, stash, reflog,
or untracked or ignored file, and a submodule only as its gitlink.
The agent commits there,
under the box's hooks and config, none of which reach the host.

**The Git remote.** The user adds the host repository's remote `box`
with `git remote add box pinfold::ROOT`, ROOT being the canonical project
root; pinfold never writes host Git configuration. Git runs it
through `git-remote-pinfold`, a link to the pinfold executable on PATH;
invoked by that name, pinfold is the helper. `pinfold update` after an
install, and first-run setup that saves a disk, create that link beside
the resolved executable, relative, only where no file or link exists;
setup prints the `ln -s` command, or names the taken path, when none is
then on PATH, and `doctor` reports a disk project's missing or foreign
one. `git fetch box` is
Crossing's fetch: branches into `refs/remotes/box/*`, and the box's new
tags into `refs/tags/*` by Git's tag rules (followed tags, or every
listed one with `--tags`). `git push box
BRANCH` is Crossing's push into the box's `refs/remotes/host/*`, and a
pushed tag lands as the box's tag. The user merges;
signing and host hooks are the user's. Uncommitted host edits do not
cross. The helper:

- offers `fetch` (with `list`) and `push`, never `connect`, `import` or
  `option`, so Git refuses `push --atomic` and `push --dry-run`;
- refuses a remote not named `box`, a URL given on the command line
  included, as Git passes it as the name; a URL whose ROOT is not the project Git
  runs in; a `GIT_DIR` other than ROOT's `.git`, so a linked worktree
  too; any of `GIT_COMMON_DIR`, `GIT_OBJECT_DIRECTORY`,
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CONFIG`, `GIT_NAMESPACE`,
  `GIT_REPLACE_REF_BASE`, `GIT_SHALLOW_FILE` or `GIT_GRAFT_FILE` set; a
  remote without `remote.NAME.url` in the configuration, as a legacy
  `.git/remotes` or `.git/branches` file names one; a configuration Git
  cannot read; a symbolic ref under `refs/remotes/NAME/`; and a
  configured `remote.NAME.fetch`, from a file or `git -c`, whose
  destination lies outside `refs/remotes/NAME/`;
- does the whole box exchange and every check at Git's `list`, answers
  with the repository's object format, the checked branches and the tags
  Fetch lists (Crossing), and moves the quarantine's packs in at
  Git's `fetch`; it serves one listing per process;
- pushes each `refs/heads/SRC:refs/heads/BRANCH` Git sends to the box's
  `refs/remotes/host/BRANCH`, and each `refs/tags/SRC:refs/tags/TAG` to
  the box's `refs/tags/TAG`, rejecting other pairings, sources (a stash,
  a commit expression) and destinations, and deletions; a box failure,
  an existing box tag at another object included, rejects every ref of
  that push. It reports each pushed branch as the box's
  `refs/remotes/host/BRANCH`, which host Git 2.29 or later reads, so Git
  leaves `refs/remotes/box/BRANCH` where the last fetch put it;
- at `list for-push`, reads the box's `refs/remotes/host/*` and
  `refs/tags/*` through Fetch's listing checks (Crossing); a byte
  after the empty line fails it, and nothing of it is written to disk.
  pinfold then keeps only entries whose id is the id of a host
  `refs/heads/*` or `refs/tags/*` ref (a tag ref's own id), from one
  `git for-each-ref`; it looks up no box-supplied id, and every id Git
  sees is one a host ref points at. It answers Git with the tags only,
  and always forces branches into `refs/remotes/host/*`, bundling and
  pushing only a branch whose box `host/NAME` is not at the host's tip;
  it runs no push in the box when none is. A lying box can only make a
  push skip or attempt a ref, and the listing never feeds a fetch. Any
  listing failure but a signal lists nothing and the push goes ahead;
- speaks Git's protocol on its own descriptors: its standard input is
  `/dev/null` and its standard output is stderr.

A refusal or failure prints `pinfold remote: DETAIL` on stderr, and the
helper exits nonzero; Git reports
it with its own exit code. A crossing refusal names `spec` or `limit`.
Both directions use a running disk owner’s box with a temporary crossing
lease, or load configuration and start a transient box on its project
disk without egress when no owner runs. With no project disk, or one
whose box never came ready (Disks), they fail and start no box. Crossing's box Git
stops repository discovery at the guest project root, so a repository
higher in `/work` is never used. Fetch
from a box path without a repository refuses as `spec`.

**First start.** A new project disk starts empty, Git project or not.
A start runs no host Git beyond admission's verification and pushes
nothing. Code enters the disk only by an
explicit step: a clone or `git init` in the box, or `git push box
BRANCH`.

## Configuration

A project's configuration is
`~/.config/pinfold/projects/<id>/pinfold.toml` under the XDG rules, where
`<id>` is the project's state id (pi layer, State). The project's image
recipe, when it has one, is `Containerfile` beside it, and its home
script `home.sh` (pi layer, Home step). Nothing in the
project folder configures pinfold. Setup I/O is interactive when stdin,
stdout and stderr are terminals and stdin's is already in canonical mode;
pinfold never changes its mode for a prompt. When the file is missing and
I/O is interactive, `-- CMD` and `start` run one setup. It takes each
setting it saves in turn, the profile and then the project mount; one the
environment decides is stated with its source, not asked.
Setup offers a profile, initially `default`.
A set `PINFOLD_PROFILE` selects the profile without asking, and setup
names it and the variable. On macOS setup then asks for the project mount, `share` (the
default) or `disk`; another answer refuses. The question names the
project root and describes each kind: a disk is isolated, and a new one
starts empty (First start); a retained disk is reused as it is. Linux has only `disk`,
does not ask, and states it once. Setup then prints the settings file's
path and the active lines it will hold, from the template that writes
it, and asks to save. Setup never runs host Git. Before saving, it runs the chosen mount's checks that need
no host Git; a refusal there saves nothing. The disk's Git verification
and the comparison with a live owner happen at the start that follows,
so their refusals leave the saved file. Confirmation saves the profile
and mount as active lines of the commented file `config edit` creates
(below). `-- CMD` continues with the original command and
arguments; `start` starts the box.
Refusal or EOF before confirmation exits 125 without creating the file.
If another caller creates the file while the prompt is open, this launch
refuses and leaves that file in place. Without interactive I/O, `-- CMD`
and `start` refuse as `no-config` and leave stdin untouched. `build`, `config` and
the Git remote always refuse as `no-config`. The diagnostic names the interactive
`pinfold -- pi` and `pinfold -- sh` setup commands.
`doctor` reports it as a finding. An unreadable file
or a dangling symlink fails. `pinfold config edit` checks a project as
below, with the profile a run would select (a profile that cannot be
loaded adds no paths, so the editor still opens), creates the file in one step when it is missing, holding the
project mount below and commented examples of the other keys, says so,
and opens it in `$VISUAL`, else `$EDITOR`, else
`vi`; it exits with the editor's code. On Linux every project command
outside Git, `config edit` included, is refused as `not-git`.

The project mount is required. `config edit` creates
`mounts = [{ host = ".", kind = "share" }]` on macOS and
`mounts = [{ host = ".", kind = "disk" }]` on Linux. Further entries are
folders, `{ host = "PATH", guest = "/ABS/PATH" }`, with `kind = "readonly"`
the default; kinds are as in Mounts. `host` is absolute or `~/…`, which
expands under the canonical home; a relative host refuses as `spec`.
`host` and `guest` must be canonical in form: no `.` or `..` component
and no repeated or trailing slash, else `spec`. Each folder becomes a
mount of its kind in the project box (Mounts) at its host as written,
which is its startup configuration; a share folder also passes share
admission. At each box start, before its
contents are read, the host must be its own real path, with no link in
it (`spec`, naming the real path), UTF-8 (`path-not-utf8`), not at or
inside the project root by device and inode (`spec`: a box can write
the project, so a link there could choose the folder), for a share
folder not containing the project root by device and inode (`spec`),
and must not overlap a protected path (below); the box layer then checks it as a
mount host. A link swapped into a folder's path after a start is refused
at the next start; a joining client does not touch folders on the host.
A destination at, inside or containing
the project's guest root, for a project disk `/work`, `/home/pinfold` or another folder's refuses
as `spec` at a start. Other mount shapes refuse as `spec`. A change applies at the next
box start; a different folder list refuses a joining client as
`config-changed` (`mounts`). `build`, its home step included, and the
Git remote attach no folders; a malformed `mounts` list still refuses as `spec`.

A project is refused as `host-path-in-project` when any of the protected
paths listed below resolves inside it, or when a folder of it
is, lies inside or contains one (a folder reached through a link refuses
as `spec` first). This check applies before project
state or configuration is created, whether or not the project is a Git
checkout. A folder is checked at each box start, before a
box or disk is created.

Protected paths are pinfold's configuration, state or cache root, the
project's configuration directory, file, Containerfile or `home.sh`, the directory of
the selected profile and of `base`, their `pinfold.toml`,
`Containerfile`, `home`, `share`, `agents`, `agents/Containerfile` or `home.sh`,
`artifacts/`, on macOS `artifacts/init` and the supplied init's own
directory below it, and the lock
directory. Resolution follows symlinked ancestors
too, including missing suffixes.
`-- CMD`, `start`, the Git remote, `build` and `config edit` check it, and `doctor`
reports it as a finding. `config edit` skips the folders, so a
refused one can be edited out; `build`, the Git remote and `doctor`
skip them too. Project clients perform admission checks before
automatic maintenance or notices.

Layers: environment > the project's file > the selected profile's
`pinfold.toml` > built-in defaults. Each key takes the highest layer that sets it, lists
included: a list replaces the ones below it, and `allow = []` allows
nothing. An environment variable that is set, even empty, sets its key.
An override containing non-UTF-8 bytes is refused, naming only its key.
A `PINFOLD_ENV_` variable whose name is not UTF-8 is refused the same
way, as `PINFOLD_ENV_*`, naming no part of its name or value; its value
follows the `from` value rules.
Only the environment and the project's file select `profile`; a profile's
own `profile` value is ignored. `env` is the exception to whole-key
replacement: each layer replaces it name by name, so a name a lower layer
sets cannot be unset above it. A configured `HOME` is ignored:
the project box sets it, as it does the always-applied names, and
`config --json` omits it.

A `from` host variable is read once per launch, from the environment of
the client whose launch starts a new box, and a 1Password reference once
by that client (Process interface); a joining or keeping client reads
its current values only for the admission comparison. A `from` name the
box spec refuses (Process interface), a missing variable and a missing
injecting or login route variable each refuse the start before any owner
starts: the client names the key and the variable on stderr and exits 125. The value travels as a
`PINFOLD_ENV_` value does: in the environment of the detached owner and
in the admission snapshot, held in memory and
sent over the private project socket. The owner starts the box with the
snapshot's values. An `op` value travels to the owner beside the startup snapshot, never in a
host environment or in any snapshot a joining client sends; the owner refuses
as `session-protocol`, before recording anything, values that are not
exactly the declared references, each once, within the read's bounds.

| Key | Env | Default | Meaning |
|---|---|---|---|
| `profile` | `PINFOLD_PROFILE` | `default` | Profile name |
| `image` | — | — | Local image reference, independent of the profile; project overrides profile |
| `allow` | `PINFOLD_ALLOW` | `[]` | Hosts the proxy lets through |
| `routes` | `PINFOLD_ROUTES` | `{}` | Proxy routes: `name = "host:port"` for a host service, an injecting route `name = { to = "https://…", headers = { Authorization = { from = "VAR", prefix = "Bearer " } } }`, or a login route such as `name = { login = "pi", provider = "openrouter", from = "OPENROUTER_API_KEY" }` (`pi`, `claude`, `github` or `codex`; see Egress proxy) |
| `mounts` | — | — | The project mount, then folders (above); project file only |
| `cpus` | `PINFOLD_CPUS` | 4 | |
| `memory` | `PINFOLD_MEMORY` | `8G` | |
| `home_disk_size` | — | `64G` | The home disk's `size` (Disks), used only when pinfold creates it |
| `project_disk_size` | — | `64G` | A disk project's project disk `size`, likewise; a share has no project disk and ignores it |
| `env` | — | `{}` | The box's variables: `NAME = "literal"`, `NAME = { from = "VAR" }` read from the caller's environment at start, or `NAME = { from = "op://…" }` read from 1Password at start; the box spec's `env` (Process interface) |
| — | `PINFOLD_ENV_<NAME>` | — | `<NAME>` in the box from the caller's value, over `env`'s `NAME` |
| — | `PINFOLD_NO_UPDATE_CHECK` | — | `1` disables interactive update checks and notices (Updates) |

The list keys take comma-separated values in the environment:

- `PINFOLD_ALLOW`: host names; a leading `.` makes a suffix entry.
- `PINFOLD_ROUTES`: `name=host:port` pairs; an injecting or login route needs a file.

A disk size is spelled as the box spec's `size`; any other value is
refused as `spec`, naming the key, a share's `project_disk_size` included.
When a size key is set and its disk exists, filled, at another size, the
starting client prints a notice naming the key, both sizes and the disk on
stderr and starts with the disk unchanged; a joining client is not refused for a changed size key.
`disk rm` and a new start create it again, empty, at the set size.

An unknown key in the project's file or a profile's `pinfold.toml`, or a key
in the file the table above does not allow it in (`mounts` in a profile's
file), is refused, naming the file and the key.

`pinfold config` reads configuration without changing state, even when the
runtime is unavailable.
`pinfold config --json` prints the effective configuration. `env` maps each
configured box variable to its literal or its `{"from": VAR}`, VAR the
variable or the reference and never a value, a `PINFOLD_ENV_<NAME>`
as `{"from": "PINFOLD_ENV_<NAME>"}`; the box's default `PINFOLD_PROJECT` is not listed. Its `project` reports its id, home path
and `mount`, containing `kind`, canonical `host` and `guest`, the guest project root (Project mount).
`project.folders` lists each folder as `{host, guest, kind}`,
`host` as configured with `~/` expanded, `kind` `readonly` or `share`.
`project.disks.home` names the persistent home disk. `project.disks.project`
names the project disk for a disk project and is null for a share. `home_disk_size`
and `project_disk_size` give the size a new disk is created at, the default
when unset; `project_disk_size` is null for a share. `config` is the
project’s configuration file. `profile_path` is the selected profile's
directory, or null for a built-in. `image_built` reports local presence, not
managed provenance or recipe freshness: true or false when
the local catalog is readable, and null when it cannot be observed;
`image_error` names that failure. It reads only the local catalog, so it
needs no VM access (KVM on Linux), and an absent catalog reports false. `image` is the selected reference, for a recipe its agent image's; `image_source` is `explicit`,
`project` or `profile`. `containerfile` is null for an explicit image,
the project recipe's path, or `profile` for a profile recipe.

## CLI

```
pinfold -- CMD [args…]           start or join a project session
pinfold start                   keep this project's box
pinfold stop [NAME]             stop its observed box, or the named project's
pinfold build [--profile NAME] [--no-cache] [--home]   build this project's image and run its home step, or build a profile's image; prints the ref
pinfold profile [list]           list profiles: editable directory or built in
pinfold profile new NAME [--from PROFILE]   copy a profile to edit as files
pinfold disk list|rm|export … [--json]   list, remove or export managed disks (Disks)
pinfold clean [--dry-run] [--idle AGE [--all-projects]]   reclaim unused disk space; --idle AGE also removes this folder's project's state and disks if not run for AGE (a whole number and `s`, `m`, `h` or `d`), --all-projects every such project's
pinfold doctor [--artifacts] [--json]   diagnose this host and project, or list artifact pins
pinfold apparmor-profile         the AppArmor profile for this executable (Linux)
pinfold update [--check]         check for a release, or download and install it
pinfold config [ROOT] [--json]   selected project settings and image
pinfold config edit              create this project's configuration file if missing, and open it in $VISUAL or $EDITOR
git fetch box / git push box     a disk project's branches and tags, through git-remote-pinfold (Git)
pinfold box …                    boxes from a box spec (Process interface)
pinfold image build|rm NAME … [--json]   a caller's image, built from its own context, or retired (Process interface)
pinfold init                     PID 1 in the box (Linux builds)
```

`pinfold box …` and `pinfold image …` are the developer interface, the
Process interface, for integrators and the test suite.

`doctor --artifacts --json` prints one JSON array: the host `codex` helper, then
entries named `vmm` and `builder`: `name`, `version`, `path` (the helper
executable or infrastructure install directory), `cached`, and
`assets`, a list of `{url, sha256}` for this host's `os-arch`. Nothing is
downloaded. The builder asset includes `url`, `sha256` and `bytes`; its
entry also reports the recipe identity.
In a configured project plain `doctor`'s `Logins` line names each effective login route.
It reads configuration only: no value, and not whether a variable is set.
When the runtime is ready, doctor lists each running pinfold box host-wide
with its memory limit.
`doctor --json` prints the diagnostic report as structured data. Its
`config` has the `config --json` report's shape, or is null when doctor
has no project report. Its `boxes` lists those boxes as `{box,
memory_limit}`, limit in bytes. Its `config.egress.routes` holds each route as
configured, a login route with its `login`.

`pinfold --version` (`-V`) and `pinfold --help` (`-h`) answer without
touching the runtime or the state directory. Bare `pinfold` reports the
project root, box status, profile, project mount and settings path, and
the image only when it is missing. With no configuration it previews the
profile and the default mount the first run asks to confirm. It ends with
next steps and succeeds. It reads project and owner information and image
availability without creating state or starting a box.
Report commands use human output unless `--json` is requested, including
when stdout is redirected. When the reader of stdout closes early,
`box`, `disk`, `image`, `clean`, `build` and `update` finish their work
quietly with their own exit status; other commands, and every command's
help, die of SIGPIPE, or exit 141 where it is blocked, without a
diagnostic. The box protocol and guest stdio retain
their own output contracts. `--help` or `-h` after a subcommand, before any
`--`, prints that subcommand's syntax lines and exits 0, touching neither.
The first top-level `--` introduces literal command argv; subsequent
arguments are never interpreted as pinfold help. Bare `pinfold --` or an
empty command name exits 125 before project setup. Arguments must be UTF-8.
Host paths and box text in human reports and diagnostics are
control-character escaped; JSON uses normal serialization.

`start` takes no arguments and `stop` at most a project name; neither prints
to stdout on success. A project infrastructure failure exits 125.

Project discovery (Terms) reads metadata only. No configuration is parsed before a live
owner compares host roots; changed roots refuse as `config-changed` before
configuration or worktree errors. For a share, topology is established by the
Git-metadata control above. Inside a Git directory, the command refuses as
`project-in-git`.

## Guarantees

Each row is one test in the end-to-end suite.
"Shown by" names its hardest scenario and the positive control in the same
run. Testing policy is in `AGENTS.md`. Row numbers are stable; gaps are
cut rows.

| # | Guarantee | Shown by |
|---|---|---|
| 1 | **No network but loopback.** The box has no interface but loopback. Its only way out is its own proxy; without `egress` it has none. | In a box with a route, only `lo` exists and the documentation address `192.0.2.1` is unreachable. A box without `egress` connects to the proxy's port and is refused. Vsock connections to CID 2 on every port from 1 to 4096 are reset at once, not timed out: all of them in the box without `egress`, all but 3128 in the box with a route. Control: the same image with a route reaches the host fixture through the proxy; in that box, CID 2 port 3128 reaches the proxy. |
| 2 | **Only allowlisted hosts get through.** The proxy lets out only allowlisted names, never an IP literal or a name resolving to a refused address (Egress proxy). A route reaches exactly its one host service, and its log line names the method, the path without its query and the upstream status. The proxy answers `Expect: 100-continue` itself and refuses any other expectation. It forwards HTTP/1.1 `Transfer-Encoding: chunked` request bodies cleanly and refuses ambiguous framing. A refusal's response names the reason its log line records. An `egress.allow` entry ending in `.` is refused `spec`, as is a suffix entry with an `xn--` label. | A spec allowing `.com.`, and one allowing `.foo.XN--p1ai`, is each refused `spec`, naming the entry; control: the same spec without it comes ready. `localhost` and the host's own address are put on the allowlist and requested; each gets a 403, logged `loopback` and `ip literal`. A CONNECT to an allowlisted name whose ClientHello SNI names another host is accepted, then refused and logged `sni mismatch`. `example.com` gets a 403 logged `not allowlisted`, over CONNECT and over plain HTTP whose Host header names `api.github.com`. For each of these 403s, the `Proxy-Status` `details` curl shows in the box equals the logged reason. Control: in the same box, `api.github.com` answers, over plain HTTP too with a Host header naming `example.com`, and a route reaches the host fixture with the Host header rewritten; its log line names the method, the path without its query and the upstream status. A POST to the route with `Expect: 100-continue`, from a curl that waits longer for `100 Continue` than its own bound, reaches a second host fixture that answers 200 only to the body the box sent, and that fixture receives no `Expect`; one with another expectation in an `Expect` field between two `100-continue` ones gets 417 logged `expectation unsupported`, whose `Proxy-Status` `details` equals that reason, and reaches no fixture. A chunked POST to that second fixture answers 200 with the body delivered, while a request carrying both `Transfer-Encoding: chunked` and `Content-Length` gets 400 logged `ambiguous framing` and reaches no fixture. |
| 5 | **Nothing can gain privileges.** Box work runs as the host uid with no capabilities and cannot regain privileges, in a VM with its own kernel. | In a box on the built-in `base` image, a grandchild of an exec'd command (fork then exec) has the host uid, every capability set empty and `NoNewPrivs` 1, and its `unshare -U` fails with `ENOSPC`. The box's root is not writable, and its `/tmp` is. PID 1 keeps only `CAP_SYS_ADMIN` and `CAP_SYS_TIME` and has `NoNewPrivs` 1 in `/proc/1/status`, read through `box exec`, and the exec service is the host uid with every capability set empty. Control: a plain child runs in the same box, and the grandchild's `unshare(0)` succeeds. Two boxes report different `/proc/sys/kernel/random/boot_id` values, and on Linux each differs from the host's, so each box boots its own kernel. |
| 8 | **Losing the owner fails closed.** If the owner dies, the box loses its way out, and on Linux its VM ends with it. Its claim stays unclean, refusing its name, until a prune retires it once the VM is gone. | A request through the box's route reaches a host fixture that holds it open. SIGKILL of `box up` closes that connection; another state root sees the owner dead and the box `unclean`, a restart of the name is refused `name-in-use`, `box prune` retires the claim, and the name is reusable. SIGKILL of a detached project owner while a session runs makes the client exit 125; on Linux no host process is left below the owner, the VMM included. Control: before the kill, another state root lists the owner alive. |
| 10 | **Disk-project branches and tags cross only through the Git remote.** A fetch writes box branches only under `refs/remotes/box/*` and adds only new tags; it never moves or deletes the host's own branches or tags, except as the threat model lists. A push lands only in the box's `refs/remotes/host/*` and its tags. Crossing carries no hook or configuration. | (a) A box that writes its own listing names a branch at a host-only commit. `git fetch box` fails naming that branch, no ref under `refs/remotes/box/` changes, and `.git/objects` is unchanged. So does a bundle whose pack also carries an unreachable tag of a tag of a missing commit, failing naming that commit; and, with the host a partial clone of a local promisor, a listing that names the branch at a commit only the promisor holds and a bundle naming it as a prerequisite. (b) Separately, a valid listing carries a tag named like a host tag at another object. After `git fetch --force --tags --prune --prune-tags box`, every host tag and branch is where it was. The box then commits hooks under every client-side name, `core.hooksPath`, `.husky/` and `.githooks/`; the host fetches, merges and checks out twice, and nothing planted runs. With `push.followTags`, `git push box main` lands main only in the box's `refs/remotes/host/main` and its annotated tags as box tags, and changes no box working-tree file; after it and after a repeat, the host's `refs/remotes/box/main` is the box's own main. A fresh start leaves the guest project root `/work/<name>` empty and the host's `.git/config` byte-identical; the first push creates the box repository. Control: a host hook runs, and a legitimate branch and new tag land under `refs/remotes/box/*` and `refs/tags/*`. |
| 11 | **Disks persist and attach exclusively.** A disk outlives its box. One box at a time writes it, and a disk left unclean is not read until a writable run recovers it. Free extents of at least 1 MiB inside a disk are returned to the host by the next stop. | Two writable `up`s race for one new disk: exactly one runs, and the other is refused `disk-in-use`. After the writer's owner is SIGKILLed, a read-only attachment is refused `disk-in-use` while the dead box's claim stands; once `box prune` retires it, the same attachment is refused `disk-unclean` until a writable run ends. `disk rm` is refused `disk-in-use` while the dead box's claim stands; after the last box, it removes the image file. The writable run that recovers the disk writes a 256 MiB file, deletes it and makes the disk's root mode 0700; after the stop, the image's allocated bytes on the host are at least 240 MiB below where they stood after the delete. Control: a file one box writes is read by the next box that attaches the disk and, after that trim, by the read-only box; the image grew by at least 240 MiB when the file was written. |
| 15 | **Cleanup removes only what pinfold made, and never a live project.** `clean` never removes a live project's state or disks, host files, the newest image of a project whose state remains, or an image a box uses; `clean --idle` without `--all-projects` removes only the current folder's project; and `clean --dry-run` removes nothing. | A kept project with a live box and no clients, its image a retired profile's, beside an idle project with a project image and its agent image, a second retired profile's image and an artifact version no pin names. `clean --dry-run` from a state root whose daily pass is due keeps that version. `clean --idle 0s` from the live project's folder keeps the idle project's state, disks and images, and the live box's image; `box up` finds both. Then `clean --idle 0s --all-projects` keeps the live project's: its state directory is unchanged, its disks remain, and a write still reads back through its box. The idle project's checkout tree and configuration file are unchanged. Control: that clean removes the second retired profile's image (`box up` refuses `image-missing`); `clean --idle 0s` from the idle project's own folder removes its state, disks and images and the unpinned version. |
| 26 | **Credentials stay on the host.** pinfold adds a route's credential at the proxy, on every request to a routed host, followed URLs included, and never puts it in the box; an upstream that returns it can still hand it back (threat model). Optional `methods` and `paths` restrict a route on segment boundaries, strip method-override headers, and refuse raw or single-encoded traversal. A `from` variable's, 1Password reference's or `PINFOLD_ENV_` value reaches the box's environment, never host argv, the runtime's records or a file pinfold writes. | One box with a scoped injecting route (`methods = ["GET"]`, `paths = ["/v1"]`), a scoped Claude login route (`methods = ["POST"]`, `paths = ["/v1"]`) and GitHub and Pi login routes at host fixtures, plus a `from` variable, a 1Password reference (a stand-in `op`) and a `PINFOLD_ENV_` value. A launch whose reference the stand-in refuses exits 125 with none of `op`'s output. Out-of-scope requests to the injecting route (wrong method, `/v10/ok` segment-boundary mismatch, `/v1/../secret`, `/v1/..;/secret`, `/v1/%2e%2e/secret`, `/v1/%2fsecret`) and over TLS to the Claude login route (wrong method, `/v2/messages`) each get 403 logged `route scope` with no upstream request, and `X-HTTP-Method-Override` is stripped on the method-scoped route. The guest sends its own credential fields, in other letter cases and under a `Connection` nomination, through each route, a followed `upload_url` included: each fixture receives only the host's credential, and a credential query gets 403 `login credential query` with no upstream request. No route credential, plain, hex or as the GitHub Basic value, is in the box's environment, any file it can read, its home disk or the egress log. On the host no secret, plain, hex or as that Basic value, is in any file under the state, config or cache roots or in any process argv; the one exemption is the `from`, reference and `PINFOLD_ENV_` values on the home disk and the box's `/tmp` scratch image, which box work writes. A configuration literal is in its own file and no other. Control: the same request without the query and `GET /v1`, `GET /v1/ok`, and `GET /v1/ok?x=/../` on the injecting route succeed; the `from`, reference and `PINFOLD_ENV_` values arrive in the box's environment; the box search and the host sweep each find the box's canary on the home disk, and `ps` one in the session's argv; the session differing only in the refused reference starts; Claude and Pi each complete a fixture exchange through their generated configuration. |
| 38 | **Every egress decision is recorded, or the box stops.** Each run has its own egress log and launch record. The launch record is the policy applied at start. | The live egress log is padded to one byte below its 128 MiB cap. The next route request stops the owner with `audit-log` and exit 1, and the log's length is unchanged. Control: in a second run of the same name under another allowlist and memory, an allowed and a refused request each appear once in that run's log, and the first run's log and launch record are unchanged. Each run's launch record names the allowlist, routes, cpus and memory it applied, and env names without values. |
| 43 | **The VMM reaches only its own box.** Linux only: macOS has no pinfold jail. Each VMM runs as the user in its own jail and sees only its own box's files. | Two boxes up, one with a detached owner. Each VMM process is the user's, with `CapBnd` 0, in user, mount, PID, network, IPC and UTS namespaces of its own. Through `/proc/PID/root` it sees its own disk and not the other box's; no directory from the home is mounted in it but its own vsock socket directory; its jail holds no socket but those in its own vsock socket directory, so no project session or shutdown control socket; every descriptor it holds is in its jail, `/dev/null` or an anonymous kernel object. Control: its own disk is visible. |
| 44 | **Image work stays in its own VM.** A build's RUN steps have no network but the build's proxy, which refuses the Egress proxy's refused addresses. | In one build, a RUN step's direct connection to a public address, bypassing the proxy, fails; through the proxy `localhost` gets a 403 whose `Proxy-Status` `details`, seen by the RUN step, is `loopback`. Control: in the same RUN step, `example.com` answers through the proxy, and the host reaches the address the direct connection tried. |
| 45 | **Disk export writes only a new destination.** Export copies a stopped disk's files into a new directory, never over an existing one, and follows no box-planted link. | A stopped disk holding a symlink to a host path and an executable file is exported. The link is copied as a link and its target is untouched; the file stays executable. Export to an existing destination, a dangling symlink, is refused `destination-exists` and leaves the link unchanged. Control: export into a new destination succeeds. |
| 47 | **A project's sessions share one box.** All of a project's sessions use one box under its startup configuration. One session ending does not end another, and a client with different configuration is refused. Only the launch that starts the box runs `op`. | Two simultaneous first launches, each with a stand-in `op` first on PATH that gives the reference's value, share one owner and generation, and that stand-in is asked once; the box has its value. Killing one client ends its command group while the other keeps working, and SIGKILL of a fetch's Git alone ends the box command it hung, even one that ignores TERM. A client whose `from` variable holds another value is refused `config-changed` naming `env.values`, and one whose 1Password reference differs naming `env.names`. Every later client of the project (the same-value join, the three refused ones, and the exit-code runs) has instead a stand-in `op` that refuses every read first on PATH, and none asks it. After the configuration file's allowlist changes mid-run, a new client is refused `config-changed` naming `allow`, and for the running session the started allowlist still decides. Commands get literal argv, empty arguments and `--help` included; exits 0, 23, 126 and 127 pass through. Control: the same `from` value joins and has the reference's value. |
| 48 | **A share reaches only its folder by path, a read-only folder is read-only, and a project holding a protected path is refused.** Through a share the box reaches no host path outside its declared directory; a hard link inside the share to an outside file is not covered (threat model). A project's read-only folder is readable in the box and not writable through it. On macOS no mount or disk lies below a mount's destination. A project holding a protected path, or with a read-only folder overlapping one, is refused. On Linux, which has no shares, the refusal runs for a disk project. | With the project's configuration directory symlinked into the checkout, `-- CMD` and `config edit` are refused `host-path-in-project` and create no state. Separately, with only the selected profile's directory symlinked in, and on macOS with only the supplied init's own directory under `artifacts/init` symlinked into a project with no configuration, the same two commands are refused the same way. A project whose read-only folder is a real directory inside the state root is refused `host-path-in-project` by `-- CMD` at the box start, with the state tree unchanged; with that folder replaced by a host fixture folder at a fresh guest path, the box reads the fixture's unique file there, a write of bytes to it fails `EROFS` and the host file is unchanged. In a running share, the box follows an outward symlink and cannot read an unmounted host fixture. On macOS a `box up` whose read-only mount's destination lies below another read-only mount's is refused `spec`. Control: with each symlink removed the same project runs, and the same `box up` with the two mounts side by side starts. |

## Code

Rust. Each Linux build is a static musl binary.

| Target | Role |
|---|---|
| `aarch64-apple-darwin` | macOS CLI |
| `aarch64-unknown-linux-musl` | init on Macs |
| `x86_64-unknown-linux-musl` | Linux x64 CLI and init |

Dependencies: `tokio`, `httparse`, `serde`, `serde_json`, `toml`, `nix`
(with `socket` for vsock, `net` for the proxy's upstream addresses,
`sched` and `mount` for the VMM jail; Landlock
through nix's `libc` syscalls), `objc2`, `objc2-foundation`,
`objc2-virtualization`, `block2` and `dispatch2` (the owner's serial
queue) for VZ on macOS,
`ring` for host SHA-256 and the box CA's keys and signatures, and TLS for routes: `rustls` (ring) as the upstream client with
`rustls-native-certs` for the host's roots, and as the box-side server for routed
hosts. The CA and leaf certificates are a fixed DER template in pinfold.
SNI comes from rustls's ClientHello acceptor. The Public Suffix List is
data, `crates/pinfold/public_suffix_list.dat`, embedded with `include_str!`.

- Platform dirs are the literal XDG-style paths on both OSes:
  `~/.config/pinfold`, `~/.local/state/pinfold` and `~/.cache/pinfold`,
  with `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` honored.
