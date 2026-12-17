# pinfold

Run a coding agent in a disposable Linux micro-VM (a box) on macOS 26+ Apple silicon via Virtualization.framework.

Each project is named and host-free: pinfold never discovers a project from your working directory. A box has no network interface except loopback. All egress goes through a per-box allowlisting proxy on vsock, and routed credentials stay on the host. Each project has persistent disks at `/home/pinfold` and `/work`, plus optional host folder mounts.

- **Binding spec:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- **Requirements:** macOS 26+, Apple silicon, state root on APFS.

## Install

Download the `aarch64-apple-darwin` binary and `SHA256SUMS` from the GitHub release page, verify, and install:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-aarch64-apple-darwin ~/.local/bin/pinfold
```

The binary is ad-hoc signed, not notarized. Clear quarantine on a browser download:

```sh
xattr -d com.apple.quarantine ~/.local/bin/pinfold
```

Upgrade with `pinfold update` (`--check` checks only; close active boxes and commands first). See [Updates](docs/ARCHITECTURE.md#updates).

To build from a checkout (requires `zig` and `cargo install cargo-zigbuild`):

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release
scripts/sign.sh target/release/pinfold
mkdir -p ~/.local/bin
install -m 0755 target/release/pinfold ~/.local/bin/pinfold
```

## Quickstart

Select a project with `NAME`, `-p NAME`, or `PINFOLD_PROJECT=NAME` (names match `[a-z0-9][a-z0-9._-]*`, up to 32 bytes).

```sh
pinfold start myproj                      # keep a box running (prompts on first run)
pinfold -p myproj -- pi                   # run an interactive command
pinfold cp ./notes.md myproj:notes.md     # copy a file in (relative to /work/myproj)
pinfold cp myproj:out/ .                  # copy a directory out
pinfold stop myproj                       # shut down the box
```

On the first interactive `start` or `-- CMD`, pinfold prompts to pick a profile, writes `~/.config/pinfold/projects/myproj/pinfold.toml`, and offers to build a missing managed image (requires network). For non-interactive scripts, run `pinfold config edit myproj` and `pinfold build myproj` first.

Without `pinfold start`, a box starts for `-- CMD` and stops when its last session ends. `pinfold cp` requires a running box. Pass `-f` to overwrite an existing destination, or `-` on the host side to stream a single file to stdout or from stdin.

Commands run inside `/work/<name>` (`$PINFOLD_PROJECT` in the box). Arguments after `--` pass literally, and the command's exit code passes through. Project command failures (`--`, `start`, `stop`) exit 125; other CLI commands exit 1.

The `default` profile installs `pi`, `claude`, `codex`, `codex-code-mode-host`, and `agy` on `PATH` (`cat /opt/pinfold/agents/install.txt` shows versions). Run `pinfold build myproj` (or `--no-cache`) to rebuild when `image-outdated` appears or to update agents.

## Configuration and profiles

Edit a project's settings with `pinfold config edit NAME` (`~/.config/pinfold/projects/<name>/pinfold.toml`). Precedence is environment > project file > profile `pinfold.toml` > defaults. Changes apply on the next box start.

| Key | Env | Default | Notes |
|---|---|---|---|
| `profile` | `PINFOLD_PROFILE` | `default` | Built-in or user profile name |
| `image` | — | — | Local image reference; overrides profile recipe |
| `cpus` | `PINFOLD_CPUS` | `4` | vCPU count |
| `memory` | `PINFOLD_MEMORY` | `8G` | Ceiling; balloon returns freed RAM under pressure |
| `allow` | `PINFOLD_ALLOW` | `[]` | Allowed hosts (`.suffix` for subdomains); replaces profile list |
| `extra_allow` | — | — | Project file only; appends to profile `allow` (not with `allow`) |
| `routes` | `PINFOLD_ROUTES` | `{}` | Login, injecting, or `host:port` routes; replaces profile `routes` |
| `mounts` | — | `[]` | Project file only; extra host folders |
| `home_disk_size` | — | `64G` | Size when creating `/home/pinfold` |
| `project_disk_size` | — | `64G` | Size when creating `/work` |
| `env` | — | `{}` | Merged by key across layers |

Set `PINFOLD_ENV_<NAME>` on the host to inject `<NAME>` at box start (must match when joining a running box). Set `PINFOLD_NO_UPDATE_CHECK=1` to disable interactive update checks and bundled-profile notices.

### Routes and credentials

Wherever `from` names a secret (`[env]`, injecting route headers, or `claude`, `github`, and `pi` login routes), use a host environment variable name (`"VAR"`) or a 1Password reference (`"op://VAULT/ITEM/FIELD"`), read once when starting a box. `op` must be on `PATH` and signed in.

Processes in the box can read `[env]`, so keep credentials in `routes`. Routed hosts terminate TLS at the proxy, inject the host credential, and need no `allow` entry. Blocked requests carry `Proxy-Status: pinfold; …` (visible with `curl -v`).

| | `/login` in the box | Login route in `routes` |
|---|---|---|
| Credential | On the project's home disk | On the host; placeholder in the box |
| Box can read it | Yes | Not directly (an echoing upstream still returns it) |
| Scope | That project; persists across `stop` | Every project using that profile (or that project) |

```toml
# Host Codex login (sign in on the host first); omit `from`
[routes.codex]
login = "codex"

[routes.pi-codex]
login = "pi"
provider = "openai-codex"

# Claude setup-token from env or 1Password
[routes.anthropic]
login = "claude"
from = "op://Private/Claude setup token/credential"

# GitHub token (git, gh api --paginate, gh release download/upload; gh run download is unsupported)
[routes.github]
login = "github"
from = "GITHUB_TOKEN"
```

Pi login routes also support `provider = "openrouter"`, `"openai"`, `"anthropic"`, `"anthropic-subscription"`, and `"google"` with `from`. See [Egress proxy](docs/ARCHITECTURE.md#egress-proxy) for injecting routes, `methods`/`paths` scoping, host-service routes, and CA trust.

### Mounts

Host folders are optional and declared in the project file. `host` must be absolute or `~/…` with no symlinks. `kind` defaults to `"readonly"`; `kind = "share"` is writable, including `.git`.

```toml
mounts = [
  { host = "~/notes/dataset", guest = "/notes" },
  { host = "~/scratch", guest = "/scratch", kind = "share" },
]
```

Writable shares let the box modify host files and Git history, and host tools can execute box-written files. See [Mounts](docs/ARCHITECTURE.md#mounts) and [Threat model](docs/ARCHITECTURE.md#threat-model).

### Disks and memory

Each project has two persistent XFS disks with reflink enabled: `pin-<name>-home` at `/home/pinfold` and `pin-<name>-project` at `/work`. `cp --reflink=always` copies trees within a disk without duplicating data. `/tmp` is an ephemeral 64 GiB scratch disk recreated on every start.

Disk size keys apply only when a disk is created. Grow an unattached, clean disk offline with `pinfold disk resize NAME SIZE`, or export it to a new directory with `pinfold disk export NAME DEST`.

Each box includes a memory balloon (returns freed memory under host pressure) and `/dev/zram0` compressed swap at half of guest RAM. See [Disks](docs/ARCHITECTURE.md#disks) and [Memory](docs/ARCHITECTURE.md#memory).

### Profiles

Two profiles are built in: `base` (Debian, no agents or allowlist) and `default` (adds agents, seeds, and agent hosts). User profiles live in `~/.config/pinfold/profiles/<name>/`. Copy `default` (or pass `--from PROFILE`) to customize:

```sh
pinfold profile new mine
pinfold build --profile mine
```

Put extra packages in `Containerfile`, missing-only `$HOME` seeds in `home/`, read-only files in `share/` (built into `/opt/pinfold/profile`), and an optional idempotent `home.sh` in the profile or project directory (runs during `pinfold build NAME`; `--home` forces a rerun). See [Profiles](docs/ARCHITECTURE.md#profiles) and [Images](docs/ARCHITECTURE.md#images).

### Fresh state

To reset a project's disks, copy out needed files, stop the box, inspect disk names, and remove them (never delete disk files directly):

```sh
pinfold stop myproj
pinfold config myproj --json   # check project.disks.home and project.disks.project
pinfold disk rm pin-myproj-home
pinfold disk rm pin-myproj-project
```

## Day-to-day commands

```sh
pinfold                                  # show PINFOLD_PROJECT status or list projects
pinfold list [--json]                    # list configured and running projects
pinfold [-p NAME] -- CMD [args…]         # run a command in a project box
pinfold start [NAME]                     # start and keep a project box running
pinfold stop [NAME]                      # shut down a project box
pinfold cp [--force|-f] SRC DST          # copy between host and a running box
pinfold config [NAME] [--json]           # show effective project settings
pinfold config edit [NAME]               # create or edit a project's pinfold.toml
pinfold build [NAME] [--no-cache] [--home]
pinfold build --profile NAME [--no-cache]
pinfold events [NAME] [--limit N] [--after CURSOR] [--follow] [--json]
pinfold stat [NAME] [--json]             # memory, PIDs, and OOM kills
pinfold profile [list]
pinfold profile new NAME [--from PROFILE]
pinfold disk list|rm|resize|export … [--json]
pinfold clean [--dry-run] [--idle AGE (NAME|--all-projects)]
pinfold doctor [NAME] [--artifacts] [--json]
pinfold update [--check]
```

`AGE` is a whole number with `s`, `m`, `h`, or `d` (for example `30d`). `clean --idle` ignores `PINFOLD_PROJECT`; pass an explicit project name or `--all-projects`.

For programmatic callers, see `pinfold box` and `pinfold image` in [Process interface](docs/ARCHITECTURE.md#process-interface).

## Delegating from another agent

```sh
pinfold start NAME
pinfold -p NAME -- pi -p "TASK" </dev/null
pinfold -p NAME -- pi -p --continue "FOLLOW-UP" </dev/null
pinfold cp NAME:path/to/output .
pinfold stop NAME
```

Treat box output and copied files as untrusted. See [skills/pinfold-delegate/SKILL.md](skills/pinfold-delegate/SKILL.md).

## Rex integration and previews

Bundled profiles do not include Rex. Install the Linux `rex` binary in a custom profile or project `Containerfile`:

```dockerfile
RUN curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh -s -- --tarball
```

Turn off Remote Control in the Rex app, then run `pinfold start NAME` in a Rex pane. Pinfold starts `rex` inside the box and prints a `unix://` address to add once under **Add Remote Host…**.

In a Rex session, clicking a loopback link forwards a Mac loopback port into the box and opens the guest-served page in the Mac browser, outside the proxy. Review the [Rex relay](docs/ARCHITECTURE.md#pi-layer) contract and [Threat model](docs/ARCHITECTURE.md#threat-model) before enabling it.

## Limits

The proxy refuses names that resolve into `198.18.0.0/15`, so a host fake-IP DNS proxy (such as Surge or Clash) breaks box egress. Turn fake-IP off for pinfold's hosts.

## Further reading

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) holds the binding specification, including [Configuration](docs/ARCHITECTURE.md#configuration), [Egress proxy](docs/ARCHITECTURE.md#egress-proxy), [CLI](docs/ARCHITECTURE.md#cli), [Threat model](docs/ARCHITECTURE.md#threat-model), and [Guarantees](docs/ARCHITECTURE.md#guarantees).
