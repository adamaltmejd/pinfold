# Box interface, spec, and run records

Owns the programmatic `core` box CLI (`pinfold box *`), `spec.json` contract, secret resolution, mount/disk spec rules, and retained run records. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Process interface

```text
pinfold box up < spec.json                                     # prints ready, holds box, ends with down
pinfold box exec BOX [--tty] -- argv…                          # stdio through, exit code back
pinfold box cp BOX [--force|-f] SRC DST                        # copy between host and running box
pinfold box stat BOX                                           # memory, pids, and OOM kills JSON
pinfold box down BOX                                           # ask owner to tear down; absent exits 0
pinfold box list --label KEY[=VALUE]…                          # JSON lines; repeat --label to AND
pinfold box prune                                              # remove boxes whose up is gone
pinfold box inspect RUN                                        # one JSON object of retained records
pinfold box events RUN [--limit N] [--after CURSOR] [--follow] # JSON page, or JSON lines with --follow
```

See [storage.md](storage.md) for `pinfold disk *` (`list`, `rm`, `resize`, `export`) and [images.md](images.md) for `pinfold image *` (`build`, `rm`).

### `box up`

Reads a box spec from stdin. Every `up` ends stdout with exactly one of `refused`, `failed`, or `down`.

Once the box accepts `exec`, `up` prints one `ready` line:

```json
{"event":"ready","box":NAME,"run_id":ID,"owner":PID,"labels":{…},"image":{"id":ID,"ref":REF},"egress_log":PATH|null}
```

- `run_id`: the box's `dev.pinfold.generation` label, 64 lowercase hex characters, fresh on every `up`.
- `owner`: the `box up` PID.
- `labels`: the box's full label set as recorded in its claim, image labels included. At `up`, the image's `dev.pinfold.*` identity labels are copied onto the box unless pinfold set that label itself (such as a project box's `dev.pinfold.project`).
- `image.id`: the image `up` resolved `image` to; `image.ref`: the reference from the spec (or its profile). Because `list` spells `ref` as the claim records it, callers compare images by `id`.
- `egress_log`: absolute path of the egress log ([proxy.md](proxy.md)), or `null` without `egress`.

`up` boots the resolved `image.id` under a lease taken at resolution so a moved tag cannot change what runs. A project start whose tag moves between the client's and owner's configuration check gets `config-changed` naming `image.id`; if it moves after the owner's check, it gets `owner-unavailable`.

The caller keeps `up`'s stdin open for the life of the box; closing it triggers `down`. After teardown, `up` prints:

```json
{"event":"down","box":NAME,"run_id":ID|null,"reason":REASON}
```

- `REASON` is `stdin-closed`, `signal` (`SIGTERM`, `SIGINT`, or an accepted `box down`), `audit-log` (an egress log append failed or would exceed its cap, or the proxy stopped serving), or `exited` (the VM ended on its own; `detail` carries `restarted`, `stopped`, or `error`, see [runtime.md](runtime.md)).
- **Unclean stop:** when a requested stop's unmount fails or goes unanswered with a writable disk attached, `up` says on stderr that the disks were not unmounted cleanly and recent writes may be missing. `detail` carries that text and the cause, unless the reason is `exited`.
- Exit code: `0` for `stdin-closed` and `signal`; `1` for `exited`, `audit-log`, and an unclean stop.
- `box` is `null` if a signal ended `up` before the spec parsed; `run_id` is `null` if ended before `ready`.

On refusal, `up` prints one line instead of `ready` and exits `1`:

```json
{"event":"refused","box":NAME,"reason":REASON,"detail":TEXT}
```

- `REASON` is `spec`, `profile`, `runtime`, `image-missing`, `name-in-use`, `login`, `disk-in-use`, `disk-unclean`, `runtime-path`, or `limit` ([storage.md](storage.md)).
- `box` is the `name` of stdin's first JSON value when it is an object with a string `name`, else `null`.
- Early refusals create no box, box state, disk, seeds, or extracted profile resources. `disk-in-use`, `disk-unclean`, and `limit` are decided after the claim; they release it and leave no state.
- `image-missing` means `up` could not resolve `image` in the local image catalog ([images.md](images.md)).

When `up` fails after it began creating, it runs failed-start cleanup, prints one line instead of `ready` or `down`, and exits `1`:

```json
{"event":"failed","box":NAME,"detail":TEXT}
```

Failed-start cleanup retires the claim and removes its state once no VM of it holds an image ([runtime.md](runtime.md)); otherwise the claim, state, and disks remain unclean. Fetched artifacts and stable coordination lock files may remain.

### `box exec`

Passes stdio through and returns the command's exit code. On an absent box, or before startup completes, it exits `3` with `pinfold box exec: no box named ...` without running the command.

### `box cp`

Copies a file, symlink, or directory recursively between the host and a running box, executing inside the box as the box user.

- Exactly one of `SRC` and `DST` begins with `:` to name a guest path; relative guest paths resolve against `$HOME` (or `/` when unset).
- `-` on the host side streams a single regular file from stdin or to stdout.
- Copying into an existing directory places the source inside it.
- Existing destinations are refused with `destination-exists` unless `--force` (`-f`) is given.
- Box-to-host copies validate the untrusted guest stream under the same path, entry, size, symlink, mode, and staging rules as `disk export` ([storage.md#copy-stream-validation](storage.md#copy-stream-validation)), without following symlinks on the host.
- On an absent box, exits `3` with `pinfold box cp: no box named ...`.

### `box stat`

Prints one JSON object with every key present:

```json
{"box":NAME,"oom_kills":N|null,"memory":{"current":BYTES|null,"peak":BYTES|null,"limit":BYTES},"pids":{"current":N|null,"limit":N|null,"rejected":N|null}}
```

Every field except `memory.limit` comes from the guest kernel via init and is `null` only when init cannot read that counter. `memory.limit` is `memory` and is never `null`. `oom_kills` and `pids.rejected` are monotonic for the box's life (callers keep their own baseline); an OOM-killed command exits `137` and `oom_kills` rises, and a fork rejected by the pids cap raises `pids.rejected`. On an absent box, exits `3` with `pinfold box stat: no box named ...`.

### `box down`

Asks the box's owner to tear down over a host-only control socket, addressing the observed generation. Control sockets never enter boxes.

- An absent, empty, or flag-like name (other than `--help` and `-h`, which print help) exits `0`, prints nothing, and leaves live boxes alone.
- The owner acknowledges completion after teardown. `down` waits `40 s` (unmount's `30 s` plus `10 s`). A timed-out request fails without releasing ownership or removing a live owner's state.
- When the stop `down` itself began was unclean ([`box up`](#box-up)), the box is gone, and `down` says so on stderr and exits `1`. A `down` that arrives after a signal or stdin's end began the stop learns only that the box is gone, and exits `0`.
- Orphan removal and `prune` acquire the lifetime lock and recheck the generation before removing anything so an old observation cannot remove a replacement.
- **Claims directory:** `pinfold/<boot session>` below the per-user directory `getconf DARWIN_USER_DIR` names holds locks, owner records, and project locators. It depends on no `TMPDIR`, `HOME`, or XDG variable, and macOS never cleans it; under `/tmp` it deletes regular files over three days old. Persistent lock files are not unlinked while their boot lasts.
- **Reboot:** a claim from an earlier boot is dead and holds nothing. The first command to take a lock after a boot removes earlier boots' claims and their boxes' state directories, `/tmp` images included, before anything new is claimed. Disks and their unclean marks stay. A state directory that cannot be removed is reported once and left.

### `box list`

Prints one JSON line per box whose labels match every `--label` (`AND`):

```json
{"name":NAME,"labels":{…},"image":{"id":ID,"ref":REF},"owner":PID,"owner_alive":true,"created":RFC3339,"state":"running"}
```

- A box is a claim that has claimed its disks ([runtime.md](runtime.md)). `list` reads pinfold's own claims and VM liveness without querying a runtime.
- `--label KEY=VALUE` matches that value; `--label KEY` matches any value of `KEY`. Every box carries `dev.pinfold.owner`, so `--label dev.pinfold.owner` lists all boxes.
- `owner` is the `dev.pinfold.owner` PID (or `null`); `owner_alive` reports whether its generation owns the lifetime lock; `created` is the claim's RFC 3339 timestamp.
- `state` is `unclean` when the owner is gone; otherwise `running` or `stopped` according to VM process liveness ([runtime.md](runtime.md)).

### `box prune`

Removes every pinfold box on the host whose `up` is gone and no VM holds. Reports on stderr each box still held by a VM, and prints one line per removed box (nothing when none):

```json
{"event":"pruned","box":NAME,"owner":PID}
```

## Box spec (`spec.json`)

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

- **No `egress`**: no outbound network access at all.
- **`profile`**: applies the profile's `home/` ([projects.md](projects.md)) and, if `image` is absent, its agent image (or `localhost/pinfold/profile-base:latest` when it has no Containerfile). Egress, env, and resources come only from the spec.
- **`PINFOLD_ALLOW`**: defaults to a comma-separated list of every host the box can reach by name—the proxy's allowlist (`egress.allow` and a GitHub login route's redirect hosts), then routed hosts—or empty without `egress`. The spec's own `env` entry wins.
- **Reserved prefixes**: a label key starting with `dev.pinfold.` is refused as `spec`, naming it (reserved for pinfold). A disk `name` starting with `pin-` is refused as `spec`, naming it (reserved for projects, [projects.md](projects.md)).
- **`memory`**: whole number followed by `M` or `G`, at least `256M`; anything else is refused as `spec`, naming it.
- **`cpus`**: positive integer (floats excluded); anything else is refused as `spec`, naming it.
- **Unknown keys**: an unknown key at any level of the spec is refused as `spec`, naming the key; pinfold never applies a spec partially.
- **Egress spec validation**: see [proxy.md](proxy.md#allowlist-and-route-validation) for `host:port`, trailing-`.`, and Public Suffix List rules.

## Secret resolution (`from` and `op://`)

- `env` is exact apart from always-applied values ([ARCHITECTURE.md#always-applied](../ARCHITECTURE.md#always-applied)); nothing is inherited from the caller.
- An env name must match `[A-Za-z_][A-Za-z0-9_]*`; any other name is refused as `spec`, naming it. A literal value containing NUL is refused as `spec`, naming only the variable.
- `{ "from": "NAME" }` reads the caller's environment variable; `{ "from": "op://VAULT/ITEM/FIELD" }` reads from 1Password.
- A `from` name (in `env`, an injecting header, or a login route) that is empty or contains `=` or NUL is never read and is refused as `spec`, naming only its key.
- A literal `HOME` also locates generated mounts ([login-routes.md](login-routes.md)), so it appears in their mount arguments and the launch record, and a refusal of such a mount may name it. Multiline values remain intact.
- Host tools pinfold invokes are looked up on the host's `PATH`, never the spec's.

### 1Password references (`op://`)

Applies wherever `from` names a secret: an `env` entry, an injecting header, or a Claude, GitHub, or Pi login route.

- **Validation**: no control character (below `0x20` or `0x7f`), at most `1024` bytes. A malformed reference, or an explicit `null` `from`, is refused as `spec`, naming only the key.
- **Timing**: only the process starting the box reads references, and only after every check that needs no secret value:
  - `box up`: after spec (including `env` and header `from`), profile, mount preparation, runtime, image, and home-seed checks, just before resolving login routes and claiming the name.
  - Starting project client: after every launch check, just before spawning the detached owner (see [projects.md](projects.md) for client-to-detached-owner IPC).
- **Execution**: runs the first `op` on the host's `PATH`, with the caller's environment, as `op read --no-newline REFERENCE`, once per distinct reference, stdin null, stderr discarded, in its own process group. A failed read or cancelled launch starts no further `op`.
- **Bounds and cancellation**: `30 s` deadline and `64 KiB` stdout cap. On deadline, cancellation, or a signal pinfold handles, the process group is killed and `op` is reaped. `SIGKILL` of the launching process leaves `op` to exit on its own.
- **Errors**: a failed read refuses the start like an unset `from` variable (`spec` for an `env` entry or injecting header; `login` for a login route), naming the key, the reference, and the cause: `op` not on `PATH`, exit status or signal, deadline, empty value, over `64 KiB`, non-UTF-8, or contains NUL. No message includes any of `op`'s output.
- **Handling**: the reference itself is not secret (it appears where a variable name does). Its resolved value follows variable value rules and never enters an environment on the host.

## Mount and disk references

See [storage.md](storage.md) for disk admission and lifecycle, [projects.md#protected-paths](projects.md#protected-paths) for protected host paths, and [login-routes.md](login-routes.md) for generated login-mount configuration.

- **Kinds**: `readonly` (default, read-only over virtio-fs) or `share` (existing canonical host directory, writable, `.git` included). A box writes only to its disks, `/tmp`, and shares.
- **Host paths**: must resolve to existing directories (`readonly` accepts symlinks to directories); unreadable or non-directory paths are refused as `spec`, naming the path. Share sources must be plain directories: admission resolves host ancestors without following a final source symlink.
- **Protected paths**: share admission resolves protected paths other than the project's own configuration files. A share source that contains or is contained by one is refused as `spec`, including targets of externally linked directories. No extra refusal applies to `readonly` mounts or disks.
- **Ownership**: guest `chown` changes nothing on the host; every file created in a share is owned by the host user.
- **Git safety**: a share destination that Git would interpret as a `safe.directory` pattern or otherwise not literally (including a trailing `/*`) is refused as `spec`.
- **Nesting and duplicates**: a mount or disk whose destination lies below any mount's destination is refused as `spec`, so PID 1 creates and follows nothing inside a live host tree. Other nesting (inside a disk) applies regardless of spec order. Two entries at the same lexical guest path (`.` and `..` resolved) are refused as `spec` before preparation.
- **Generated mounts**: login routes alone generate read-only configuration at `/etc/claude-code/managed-settings.json` (Claude), `/etc/codex/config.toml` (Codex), and `$HOME/.pi/agent/extensions/pinfold-login/index.ts` (Pi); a box with a routed host also gets its CA bundle ([proxy.md](proxy.md)). Each containing directory is one mount; Pi mounts only that named subdirectory so sibling extensions remain. Pi routes require an absolute plain `HOME` on a writable disk, including explicit images without profiles. Generated mount paths (after lexical normalization) may not overlap each other or a caller mount, contain a disk destination, or sit below a read-only disk.
- **13-device cap**: a box attaches at most `13` disks and mounts combined, including pinfold's own (`/tmp` and each generated configuration directory); more are refused as `spec`. pinfold also counts a VM's devices before starting it.
- **Disk references**:
  - `name`: validated like a profile name, named once per spec (`pin-` rejected above).
  - `size`: whole number followed by `G`, at least `1G`, default `64G`; malformed values are refused as `spec`, naming them. Caps a newly created disk and is ignored for an existing one (`disk list` reports its size).
  - `from`: host directory (checked like a mount host), read only on creation and ignored afterward. Copied without following symlinks: directories and regular files with permission bits, symlinks as links, other file types skipped. File sizes summing past `size` are refused as `limit` before copying. `from` with `readonly` is refused as `spec`.
- **Reserved guest paths**: after resolving `.` and `..`, a mount or disk guest path at or below `/proc`, `/sys`, `/dev`, `/tmp`, or `/etc/pinfold`, or at `/`, `/etc`, or `/etc/resolv.conf`, is refused as `spec`, naming it.
- **Control characters**: a mount or disk path holding an ASCII control character is refused as `spec`, naming the path.

## Run records

A run is one `up` from `ready` to its end. Records live in `~/.local/state/pinfold/runs/<run_id>/`, outside the box's state directory so they outlast teardown. The directory is `0700` and its files `0600`, created without following symlinks. Run records never enter a box.

### Launch record

Written once, atomically, after startup completes ([runtime.md](runtime.md) Lifecycle step 5) and immediately before `ready`. Failed-start cleanup removes the run's directory.

```json
{"run_id":ID,"box":NAME,"time":RFC3339,"pinfold":VERSION,"runtime":{"name":"vz","version":V|null},"image":{"id":ID,"ref":REF},"profile":NAME|null,"labels":{…},"mounts":[{"host":PATH,"guest":PATH,"kind":"readonly"|"share"}],"disks":[{"name":NAME,"guest":PATH,"readonly":BOOL}],"env":[NAME,…],"egress":{"allow":[…],"routes":{NAME:{"kind":"host-service"|"injecting"|"login","to":TARGET,"methods":[…],"paths":[…]}}}|null,"cpus":N|null,"memory":M|null}
```

- `methods` and `paths` appear on a route entry only when set. `runtime.version` is the macOS version.
- **Exclusions**: never holds an env value, header name, header value or prefix, login token, argv, or command output.
- `env` lists variable names the box received: declared names, default `PINFOLD_ALLOW`, a GitHub login route's variables, the three trust variables for a box with a routed host ([proxy.md](proxy.md)), and `PINFOLD_PROJECT` for a project box ([projects.md](projects.md)). Always-applied names and Git configuration names added by a share are omitted unless declared.
- `routes` is keyed by each host name the proxy serves (a GitHub login route appears as `github.com`, `api.github.com`, and `uploads.github.com`; a host shared by two routes is one entry). `to` is `host:port`, or its origin plus any path prefix the proxy prepends. `allow` is the allowlist applied by the proxy, including a GitHub login route's redirect hosts.
- The record captures what this run applied at start; later configuration changes do not alter it.

### Terminal and teardown records

The terminal record (`terminal.json`) is written once, after teardown, before the owner acknowledges `box down` and before `up` prints `down`:

```json
{"run_id":ID,"time":RFC3339,"reason":REASON,"detail":TEXT|null}
```

- `reason` and `detail` match the `down` line. A project owner records `sessions-ended` after its last unkept lease ends, with `null` detail unless the stop was unclean. Session argv, output, and statuses are not retained.
- Owner death and orphan pruning create no terminal record.
- A failed teardown attempt writes a separate `teardown.json` with run id, time, and reason `teardown-failed`; it does not assert runtime removal or authorize disk recovery.
- **Write failures**: no record write failure except an audit failure ([proxy.md](proxy.md)) stops a running box. A launch-record write failure fails the start with `failed`, naming it. A terminal-record write failure is reported on stderr without changing `down`, its reason, or the exit code. A run-record write never delays or alters an audit append.

### Queries (`box inspect` and `box events`)

Record `STATE` values:

| State | Meaning |
|---|---|
| `available` | Record or log is present and readable |
| `not-observed` | No terminal record (run is live, or owner died without one) |
| `not-applicable` | Run has no egress |
| `unavailable` | Unreadable, malformed, or over `64 KiB` |

Neither query reports liveness (`box list` does). Both queries take no lifetime lock, start no runtime client, and read only the run's directory, so they answer offline and while the runtime stalls.

- A `RUN` that is not 64 lowercase hex characters, a `--limit` out of range, or a cursor from another run exits `1` before any path is built.
- A run with no records (never existed or removed, [operations.md](operations.md)) exits `3` with `pinfold box inspect: no run ...` (or `events`).

`box inspect RUN` prints:

```json
{"run_id":ID,"launch":{"state":STATE,"record":{…}|null},"terminal":{"state":STATE,"record":{…}|null},"egress_log":{"state":STATE,"path":PATH|null,"bytes":N|null}}
```

When `teardown.json` is present, `inspect` includes it under `teardown` with the same `state`/`record` shape.

`box events RUN` prints complete egress-log lines from `--after`, oldest first, bounded to `--limit` lines (`1`–`100`, default `100`) and `64 KiB`:

```json
{"run_id":ID,"state":STATE,"events":[{…},…],"next":CURSOR|null,"more":BOOL}
```

- `next` is an opaque cursor after the last returned line; `more` is `true` when complete lines remained past it at the read.
- A line that is not a JSON object or exceeds `64 KiB` appears in place as `{"unreadable":true}`. An incomplete final line is omitted.
- With `--follow` (mutually exclusive with `--limit`), `events` streams each complete line from `--after` as `{"next":CURSOR,"event":{…}}` until `terminal.json` appears, the run's box is no longer live, or stdout closes. Unlike paged `events`, `--follow` errors instead of returning `"state":"unavailable"` when the egress log cannot be read; a run without egress exits `0` with no output; an absent launch record with an existing egress log drains once and exits `0`; an absent launch record with no egress log exits `3`.
