# Projects, configuration, and CLI

Owns the pi layer, detached project owners, the Rex relay, project configuration, protected paths, and the top-level CLI. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## pi layer

- **Command:** `pinfold [-p NAME] -- CMD [args…]` runs the complete literal argv in the image, including empty arguments and `--help`. No shell or implicit agent is added.
- **State:** A project stores host state under `~/.local/state/pinfold/projects/<name>/`, a persistent `pin-<name>-home` disk at `/home/pinfold`, and a persistent project disk `pin-<name>-project` at `/work` (`<name>` is the project name). Agent settings, sessions, and caches sit at their default paths in the home disk.
- **Project disk:** A new project disk starts empty; code enters by cloning or initializing in the box, or via `pinfold cp`. Export, `disk rm`, and `clean --idle` take every folder in `/work`. Configured folders appear at their guest paths.
- **Detached owner and lifetime:** One detached owner serves a named project host-wide, independently of `HOME` and XDG roots. A session ends when its command returns or its client disconnects. A departed session's command group is asked to stop ([runtime.md](runtime.md)), even while a keep request retains the box. With no session or keep request, the owner closes admission and tears down the box. Bootstrap death or a final departure racing a join, keep, or stop never admits two writable generations.
- **Startup:** After bootstrap validation, the owner claims a fresh box name and publishes control before runtime checks and image leasing. Existing name records, state, or shutdown endpoints refuse.
- **Keep and stop:** `pinfold start [NAME]` keeps the project box past its last session; repeated matching starts succeed. On success `start` prints one stderr line — `pinfold start: started` or `pinfold start: already running` — before any Rex lines. `pinfold stop [NAME]` targets the observed generation and succeeds only after teardown or confirmed absence, printing on stderr `pinfold stop: stopped` or `pinfold stop: no box running for <name>`, then any other running project boxes by name and how to stop one. `stop` never stops a replacement. Both take at most a project name and print nothing to stdout on success. Listing and lookup read owners' locators and name locks only, and never start a box. A silent owner has a 10-second control deadline; timeout leaves ownership intact. The last client and `stop` wait for acknowledged, owner-bounded teardown (not the control deadline) and remain signal-cancellable. Teardown failure is reported as `teardown-failed` on stderr and in the run record. After an unclean stop ([box.md](box.md#box-up)), `stop` and the last client report it on stderr; `stop` exits `125`, and the client keeps its command's status.
- **Copy (`cp`):** `pinfold cp [--force|-f] SRC DST` wraps `box cp` for running project boxes. `NAME:PATH` (with no `/` before `:`) targets the running project box `NAME`, resolving relative paths against `/work/<name>`; `:PATH` targets `-p NAME` or `PINFOLD_PROJECT`. When the target box is not running, `pinfold cp` refuses without starting one.
- **Working directory:** Commands start at `/work/<name>`. Trusted init creates a missing `/work/<name>` as the box user, following no link, and enters it. A non-UTF-8 path in a project box spec or configuration report is refused as `path-not-utf8`, naming its field.
- **Environment:** Core proxy variables, `PINFOLD_ALLOW`, `PINFOLD_PROJECT` (the project's guest path, unless `env` sets it), configured `env`, and `PINFOLD_ENV_*`. Cwd, terminal metadata, and the optional Herdr label are per-command execution metadata carried over private transport (never environment-setting argv) and applied after the restored box environment.
- **herdr:** No herdr socket; the TTY passes through. Each project command sets `HERDR_AGENT` to its exact first argv word (including a path), overriding any forwarded value.
- **After a run:** When the box ends for a reason other than `sessions-ended` or `signal` (such as an `audit-log` stop or init exiting), `pinfold -- CMD` prints that reason and `pinfold box inspect <run_id>` on stderr after teardown. A stop accepted during startup reports `stopped`. `CMD` owns stdout; diagnostics use stderr. Owner discovery requires no project disk; liveness that cannot be probed preserves ownership and prevents replacement.

### Home step

The selected profile's `home.sh` and the project's `home.sh` install into the home disk. Only `pinfold build` of a project runs them, after building its images and printing the ref; starts never run them ([images.md](images.md)).

- With neither script, nothing runs and no box starts.
- Otherwise, the step runs when `--home` is passed or its hash differs from the one recorded in project state after the last successful step on this home disk. The hash is a SHA-256 over each script's presence, length, and bytes (profile's first), then each of the profile's `home/` files in path order: path length, path, executable bit, length, and bytes. A home disk created after a record has no hash. A changed image alone does not trigger the step.
- The step holds launch ownership so no project box starts concurrently. If the project box is running, the step is skipped: stderr gets one `home-skipped` line naming `pinfold stop` and a new build, and `build` exits `0` (or `1` under `--home`).
- Otherwise, pinfold records the project in its state (as a start does) and removes the hash record. It starts a transient box on the agent image's unique tag: the project box minus its project disk, folders, routes, configured `env`, and `PINFOLD_ENV_*`, so egress is the project's allowlist alone.
- It copies missing seeds as a start does, then copies each profile `home/` file to `/tmp/pinfold-profile-home/<path>` with its bytes and executable bit (mode `0755` or `0644`); with no `home/` files the directory is absent. Each script (profile's first) runs under `/bin/sh` as the box user in `$HOME`, empty stdin, output on `build`'s stderr.
- A non-zero script exit, a failed copy (`/tmp` full or non-UTF-8 file path), or the box ending terminates the step: stderr gets one `home-failed` line naming the script or `home/` file and its status or box reason, and `build` exits `1`.
- The hash is recorded only after every script succeeds and the box stops cleanly ([storage.md](storage.md)). Scripts must be safe to rerun.

### Admission and secret IPC

Joining and keeping never change running policy or credentials. Different host roots or effective startup configuration refuse as `config-changed`, naming differing fields. On a known profile mismatch, the diagnostic identifies the running profile, the requested profile and its source, and how to retry. Other values and fingerprints are omitted.

Comparison uses the owner's in-memory startup snapshot, not its launch record:

- **Compared:** Host roots (config, state, and cache roots and `HOME`, each canonicalized, plus `CODEX_HOME` as set, which selects the Codex login the helper reads), profile selection, image source/reference/resolved identity, resources, mount definitions, ordered `allow` entries, complete route declarations and sources, static referenced values, and environment names, literals, and the values their `from` variables hold (a differing `from` value refuses as `config-changed` (`env.values`)). A 1Password reference compares as written (`env.names`, `routes.declarations`), never its value. An absent value and an empty value differ. Route declarations compare as parsed, so omitted `headers` or `prefix` equals an empty one.
- **Excluded:** Command metadata, refreshed Codex tokens, recipe freshness, seed/shared-file contents, and disk size keys (`home_disk_size`, `project_disk_size`).

A project admission frame is at most 16 MiB. Malformed, unsupported, or oversized private messages fail as `session-protocol`; their contents are never reported. Unavailable ownership refuses as `owner-unavailable`; an expired control deadline refuses as `owner-timeout`.

When an owner's box start is refused as `spec` or `login`, it passes the reason token and detail of `up`'s `refused` line to the client, which prints both and exits `125`. Any other refusal's detail can carry tool output, so the owner passes the token alone, which the client prints with a fixed sentence.

A `from` host variable is read once per launch from the starting client's environment, and an `op://` reference once by that client (see [box.md](box.md) for `op read` bounds); a joining or keeping client reads its current values only for the admission comparison. A `from` name the box spec refuses, a missing variable, or a missing injecting or login route variable refuses the start before any owner starts: the client names the key and variable on stderr and exits `125`.

Host `from` values travel like `PINFOLD_ENV_*` values: in the detached owner's environment and in the in-memory admission snapshot sent over the private project socket. The owner starts the box with the snapshot's values. An `op://` value travels to the owner beside the startup snapshot, never in a host environment or in any snapshot a joining client sends; before recording anything, the owner refuses as `session-protocol` values that are not exactly the declared references, each once, within the read's bounds.

## Rex relay

`pinfold start` asks its owner for a Rex relay when `REX_BLOCK` is set and stdin, stdout, and stderr are all terminals. The relay is set up only when:

1. `rex` runs in the box (`rex --autostart=false version` succeeds).
2. The Rex app's Remote Control preference (`defaults read com.superlogical.rex rex.client.remoteControl`) reads `0`, checked **both before and after** the owner starts `rex server run` in the box on a fixed guest socket (with `REX_SERVER` naming that socket so `rex` in its panes reaches it).

The owner binds `<host directory>/<name>.rex`, a host-only `0600` socket outside the generation directory, and carries each connection to the guest server through its own exec of `pinfold init rex-dial`. `start` waits up to 30 seconds for the answer and prints two lines on stderr: one asking to add the address in the Rex app under Add Remote Host, then `unix://PATH` alone.

Repeated and concurrent starts share one server exec and one socket. If Remote Control is on or unreadable at either read, nothing is set up, any existing relay is closed, and `start` prints one `rex-remote-control` line. A failed setup prints one `rex-relay-failed` line. Without `rex` in the box, outside Rex, or without terminals, `start` prints nothing more.

The relay closes and its socket is removed when the guest server exits or before teardown. Owner death ends every connection and leaves a socket that refuses connections, which the next owner or `stop` removes. The relay never starts or selects a box, and pinfold never drives the Rex app. See [threat-model.md](threat-model.md) for what the relay exposes.

## Configuration

A project's configuration is `~/.config/pinfold/projects/<name>/pinfold.toml` under XDG rules. Optional `Containerfile` and `home.sh` sit beside it.

### Interactive setup and `config edit`

Setup I/O is interactive when stdin, stdout, and stderr are terminals and stdin is already in canonical mode; pinfold never changes its mode for a prompt.

When `pinfold.toml` is missing and I/O is interactive, `-- CMD` and `start` run one setup. Setup offers a profile (initially `default`; a set `PINFOLD_PROFILE` selects it without asking, naming it and the variable), prints the file path and active lines from the template, and asks to save. Confirmation writes the profile as an active line of the commented file `config edit` creates. `-- CMD` continues with the original command and arguments; `start` starts the box.

Refusal or EOF before confirmation exits `125` without creating the file. If another caller creates the file while the prompt is open, this launch refuses and leaves that file in place. Without interactive I/O, `-- CMD` and `start` refuse as `no-config` and leave stdin untouched. `build` and `config` always refuse as `no-config`. The diagnostic names `pinfold -p NAME -- pi` and `pinfold -p NAME -- sh`. `doctor` reports it as a finding when a project is selected. An unreadable file or dangling symlink fails.

`pinfold config edit [NAME]` creates the file in one step when missing (with commented key examples), says so, and opens it in `$VISUAL`, else `$EDITOR`, else `vi`, exiting with the editor's code.

### Precedence and keys

Precedence: **environment > project `pinfold.toml` > selected profile `pinfold.toml` > built-in defaults**.

Each key takes the highest layer that sets it; a list replaces the ones below it (`allow = []` allows nothing). Exceptions and rules:

- **`extra_allow`:** Project file only. Appends deduplicated entries to the selected profile's `allow` (empty when unset). Combining `allow` and `extra_allow` in the project file refuses as `spec`. A set `PINFOLD_ALLOW` still replaces the resulting list.
- **`env`:** Merges name by name across layers, so a name set by a lower layer cannot be unset above it. A configured `HOME` is ignored (the project box sets it, like always-applied names) and omitted from `config --json`.
- **`profile`:** Selected only by environment or project file; a profile's own `profile` value is ignored.
- **Environment overrides:** Any set variable, even empty, sets its key. A non-UTF-8 override refuses, naming only its key. A `PINFOLD_ENV_` variable whose name is not UTF-8 refuses as `PINFOLD_ENV_*`, naming no part of its name or value; its value follows `from` value rules.
- **Unknown or misplaced keys:** Any unknown key in a project or profile `pinfold.toml`, or a key disallowed in that file (`mounts` or `extra_allow` in a profile's file), refuses, naming the file and key.

| Key | Env | Default | Meaning |
|---|---|---|---|
| `profile` | `PINFOLD_PROFILE` | `default` | Profile name |
| `image` | — | — | Local image reference, independent of profile; project overrides profile |
| `allow` | `PINFOLD_ALLOW` | `[]` | Hosts the proxy lets through |
| `extra_allow` | — | — | Project file only: hosts appended to profile's `allow` (not with `allow`) |
| `routes` | `PINFOLD_ROUTES` | `{}` | Proxy routes: `name = "host:port"`, injecting `name = { to = "https://…", headers = { Authorization = { from = "VAR", prefix = "Bearer " } } }`, or login `name = { login = "pi", provider = "openrouter", from = "OPENROUTER_API_KEY" }` (`pi`, `claude`, `github`, or `codex`; see [proxy.md](proxy.md), [login-routes.md](login-routes.md)) |
| `mounts` | — | `[]` | Extra host folders (below); project file only |
| `cpus` | `PINFOLD_CPUS` | `4` | Guest vCPUs |
| `memory` | `PINFOLD_MEMORY` | `8G` | Guest memory limit |
| `home_disk_size` | — | `64G` | Home disk `size` ([storage.md](storage.md)), used only when pinfold creates it |
| `project_disk_size` | — | `64G` | Project disk `size`, used only when pinfold creates it |
| `env` | — | `{}` | Box variables: `NAME = "literal"`, `NAME = { from = "VAR" }` (caller env at start), or `NAME = { from = "op://…" }` (1Password at start); see [box.md](box.md) |
| — | `PINFOLD_ENV_<NAME>` | — | `<NAME>` in the box from caller's value, overriding `env`'s `NAME` |
| — | `PINFOLD_PROJECT` | — | Default project name on the host when omitted from CLI |
| — | `PINFOLD_NO_UPDATE_CHECK` | — | `1` disables interactive update checks and `bundled-profiles-changed` notices ([operations.md](operations.md#updates)) |

Comma-separated environment lists:

- `PINFOLD_ALLOW`: host names; a leading `.` makes a suffix entry.
- `PINFOLD_ROUTES`: `name=host:port` pairs; injecting or login routes require a file.

Invalid disk sizes refuse as `spec`, naming the key. When a size key is set and its disk already exists (filled) at another size, the starting client prints a notice naming the key, both sizes, and the disk on stderr and starts with the disk unchanged. A joining client is not refused for a changed size key. `disk rm` and a new start recreate it empty at the set size.

### Project `mounts`

`mounts` is optional (default `[]`). Each entry is `{ host = "PATH", guest = "/ABS/PATH" }`, with default `kind = "readonly"` and opt-in `kind = "share"` (kinds as in [storage.md](storage.md)).

- `host` must be absolute or `~/…` (expanded under the canonical home); a relative host (including `.`) refuses as `spec`.
- `host` and `guest` must be canonical in form: no `.` or `..` component and no repeated or trailing slash, else `spec`.
- Each folder becomes a mount of its kind in the project box at `host` as written (its startup configuration); a `share` folder also passes share admission.
- At each box start, before contents are read, `host` must be its own real path with no symlink in it (`spec`, naming the real path), UTF-8 (`path-not-utf8`), and must not overlap a protected path (below); the box layer then checks it as a mount host. A symlink swapped into a folder's path after a start is refused at the next start; a joining client does not touch folders on the host.
- A destination at, inside, or containing `/work`, `/home/pinfold`, or another folder's destination refuses as `spec` at start. Other mount shapes refuse as `spec`.
- Changes apply at the next box start; a differing folder list refuses a joining client as `config-changed` (`mounts`).
- `build` (including its home step) attaches no folders; a malformed `mounts` list still refuses as `spec`.
- A folder is refused as `host-path-in-project` when any protected path resolves inside it, or when it is, lies inside, or contains one (a folder reached through a symlink refuses as `spec` first). Checked at each box start before any box or disk is created.

### Protected paths

Protected paths are:

- pinfold's configuration, state, and cache roots
- the project's configuration directory, `pinfold.toml`, `Containerfile`, and `home.sh`
- the selected profile's directory and `base`'s directory, plus their `pinfold.toml`, `Containerfile`, `home`, `share`, `agents`, `agents/Containerfile`, and `home.sh`
- `artifacts/`, `artifacts/init`, and the supplied init's own directory below it
- the host socket directory and the claims directory

Resolution follows symlinked ancestors, including missing suffixes. `-- CMD` and `start` check protected paths at box start. `config edit`, `build`, and `doctor` skip folders so a refused one can be edited out. Project clients perform admission checks before automatic maintenance or notices.

### `config --json`

`pinfold config` reads configuration without changing state, even when the runtime is unavailable. `pinfold config [NAME] --json` prints the effective configuration:

- `env`: maps each configured box variable to its literal or `{"from": VAR}` (`VAR` is the variable name or `op://` reference, never a value); `PINFOLD_ENV_<NAME>` appears as `{"from": "PINFOLD_ENV_<NAME>"}`. The box's default `PINFOLD_PROJECT` and any configured `HOME` are omitted.
- `project`: `name`, `home` path, `guest` (guest project root), `folders` (each `{host, guest, kind}`, `host` as configured with `~/` expanded, `kind` `readonly` or `share`), and `disks` (`home` and `project` persistent disk names).
- `home_disk_size`, `project_disk_size`: creation size for each new disk (default when unset).
- `config`: project's configuration file path.
- `profile_path`: selected profile's directory, or `null` for a built-in.
- `image_built`: local presence only (not managed provenance or recipe freshness): `true` or `false` when the local catalog is readable (an absent catalog reports `false`), or `null` when unobservable (`image_error` names that failure). Reads only the local catalog; needs no VM access.
- `image`: selected reference (for a recipe, its agent image's).
- `image_source`: `explicit`, `project`, or `profile`.
- `containerfile`: `null` for an explicit image, the project recipe's path, or `"profile"` for a profile recipe.

## CLI

| Command | Summary | Spec |
|---|---|---|
| `pinfold [-p NAME] -- CMD [args…]` | Start or join a project session | [pi layer](#pi-layer) |
| `pinfold list [--json]` | List configured and running projects | [list](#list-and-doctor) |
| `pinfold cp [--force\|-f] SRC DST` | Copy files or directories between host and a running project box | [pi layer](#pi-layer), [box.md](box.md) |
| `pinfold start [NAME]` | Keep this project's box | [pi layer](#pi-layer) |
| `pinfold stop [NAME]` | Stop the named project's observed box | [pi layer](#pi-layer) |
| `pinfold build [NAME\|--profile NAME] [--no-cache] [--home]` | Build a project's image and run its home step, or build a profile's image; prints the ref | [images.md](images.md), [Home step](#home-step) |
| `pinfold profile [list]` | List profiles (editable directory or built-in) | [images.md](images.md#profiles) |
| `pinfold profile new NAME [--from PROFILE]` | Copy a profile to edit as files | [images.md](images.md#profiles) |
| `pinfold disk list\|rm\|resize\|export … [--json]` | List, remove, resize, or export managed disks | [storage.md](storage.md) |
| `pinfold clean [--dry-run] [--idle AGE (NAME\|--all-projects)]` | Reclaim unused disk space | [operations.md](operations.md#maintenance) |
| `pinfold doctor [NAME] [--artifacts] [--json]` | Diagnose host and optional project, or list artifact pins | [doctor](#list-and-doctor), [operations.md](operations.md#maintenance) |
| `pinfold update [--check]` | Check for a release, or download and install it | [operations.md](operations.md#updates) |
| `pinfold config [NAME] [--json]` | Selected project settings and image | [Configuration](#configuration) |
| `pinfold config edit [NAME]` | Create project config if missing and open in `$VISUAL` or `$EDITOR` | [Configuration](#configuration) |
| `pinfold events [NAME] [--limit N] [--after CURSOR] [--follow] [--json]` | Egress events for the project's running or latest box | [box.md](box.md#run-records) |
| `pinfold stat [NAME] [--json]` | Memory, PIDs, and OOM kills for the project's running box | [box.md](box.md#process-interface) |
| `pinfold box …` | Boxes from a box spec | [box.md](box.md) |
| `pinfold image build\|rm NAME … [--json]` | Build or retire a caller image | [images.md](images.md#caller-images-image-build-and-image-rm) |

### Global rules

- **Help and version:** `pinfold --version` (`-V`) and `pinfold --help` (`-h`) answer without touching the runtime or state directory. `--help` or `-h` after a subcommand, before any `--`, prints that subcommand's syntax lines and exits `0`, touching neither.
- **Bare `pinfold`:** Shows the project named by `PINFOLD_PROJECT` (or lists configured and running projects when unset), ending with next steps, without creating state or starting a box.
- **Literal separator (`--`):** The first top-level `--` introduces literal command argv; subsequent arguments are never interpreted as pinfold help. Bare `pinfold --` or an empty command name exits `125` before project setup.
- **UTF-8:** Arguments must be UTF-8.
- **Output and escaping:** Report commands use human output unless `--json` is requested, even when stdout is redirected. The box protocol and guest stdio retain their own output contracts. Host paths and box text in human reports and diagnostics are control-character escaped; JSON uses normal serialization.
- **`SIGPIPE`:** When stdout's reader closes early, `box`, `disk`, `image`, `clean`, `build`, and `update` finish their work quietly with their own exit status. Other commands, and every command's help, die of `SIGPIPE` (or exit `141` where blocked) without a diagnostic.
- **`start` and `stop`:** Take at most a project name; neither prints to stdout on success. A project infrastructure failure exits `125`.

### `list` and `doctor`

- **`pinfold list [--json]`:** Lists configured and running projects with their status and profile. `--json` emits one JSON line per project: `name`, `status` (`running`, `starting`, `stopping`, `stopped`, or `unavailable`), `profile` (string or `null`), and `configured` (boolean).
- **`pinfold doctor` (plain):** In a configured project, the `Logins` line names each effective login route (reads configuration only: no value, and not whether a variable is set). When the runtime is ready, lists each running pinfold box host-wide with its memory limit.
- **`pinfold doctor --json`:** `config` has the shape of `config --json`, or `null` when there is no project report. `boxes` lists running boxes as `{box, memory_limit}` (limit in bytes). `config.egress.routes` holds each route as configured, login routes with their `login`.
- **`pinfold doctor --artifacts --json`:** Prints one JSON array: the host `codex` helper, then `vmm`, then `builder`. Each entry has `name`, `version`, `path` (helper executable or install directory), `cached`, and `assets` (list of `{url, sha256}` for macOS ARM64). Nothing is downloaded. The `builder` asset also includes `bytes`, and its entry also reports the recipe identity.
