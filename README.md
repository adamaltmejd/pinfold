# pinfold

Run a coding agent in a disposable micro-VM on macOS (Apple
Virtualization.framework). Each project gets its own isolated disk at `/work`
that starts empty, and explicit extra host folders can be mounted read-only or
writable (`share`).
Network egress goes through an allowlisting proxy.

- **Interactive:** `pinfold -p NAME -- pi`, `pinfold -p NAME -- claude`, `pinfold -p NAME -- codex`, `pinfold -p NAME -- agy` or `pinfold -p NAME -- sh` (or set `PINFOLD_PROJECT=NAME`).
- **List projects:** `pinfold list` (or bare `pinfold` when `PINFOLD_PROJECT` is unset).
- **Copy files:** `pinfold cp NAME:path .` / `pinfold cp local NAME:path` (or `:path` when `PINFOLD_PROJECT` is set).
- **From another agent:** `pinfold -p NAME -- pi -p` (see below).
- Spec: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

Opt-in `share` mounts let the box modify shared files and Git history, and host
tools can run box-written content; see [Mounts](docs/ARCHITECTURE.md#mounts) and
the [threat model](docs/ARCHITECTURE.md#threat-model).

## Requirements

- macOS 26+, Apple silicon; the state root must be on APFS.

## Install

Download the macOS (Apple silicon) binary and `SHA256SUMS` from the release page, verify, and install:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-aarch64-apple-darwin ~/.local/bin/pinfold
```

Upgrade with `pinfold update` (`--check` checks only; close active boxes and
commands first; [Updates](docs/ARCHITECTURE.md#updates)).

The binary is not notarized. Clear a browser download's quarantine
with `xattr -d com.apple.quarantine pinfold-*`.

Or build from a checkout (requires `zig` and `cargo install cargo-zigbuild`):

```sh
mkdir -p ~/.local/bin
rustup target add aarch64-unknown-linux-musl
cargo build --release
scripts/sign.sh target/release/pinfold
install -m 0755 target/release/pinfold ~/.local/bin/pinfold
```

## First run

Start Pi in a named project (or set `PINFOLD_PROJECT=myproj`, e.g. with `direnv`).

```sh
pinfold -p myproj -- pi
```

The first interactive `pinfold -p NAME -- CMD` or `pinfold start NAME` prompts
for a profile and offers to build a missing managed image (needs network); an
explicit `image` must exist locally. Rebuild with `pinfold build NAME` on
`image-outdated`.

Inspect state and commands with `pinfold`, `pinfold list`, `pinfold config NAME`, `pinfold events NAME`,
`pinfold stat NAME`, `pinfold doctor`, and `pinfold --help`.

For scripts, prepare the project first with `pinfold config edit NAME` and
`pinfold build NAME`. `config edit` opens
`~/.config/pinfold/projects/NAME/pinfold.toml`, created with
commented examples when missing. A project recipe is a
`Containerfile` beside it.

Persistent disks (`/home/pinfold` and `/work`) are XFS, so
`cp --reflink=always` copies a tree within one disk without its data. They
default to `64G`; see
[Configuration](docs/ARCHITECTURE.md#configuration) and
[Disks](docs/ARCHITECTURE.md#disks).

**Where an agent's login lives.**

| | `/login` in the box | Login route in `routes` |
|---|---|---|
| Credential | On the project's home disk | On the host; the box holds a placeholder |
| Box code can read it | Yes | Not directly; it can use it, and an upstream that echoes it returns it |
| Scope | That project; persists across `stop` | Every project selecting the profile |

Put a login route in the selected profile's `pinfold.toml` (for API-key providers such as Pi's `google`, `openai`, `anthropic`, and `openrouter`, or subscription logins). Pi on the host's Codex
subscription (sign in with Codex on the host first):

```toml
[routes.openai]
login = "pi"
provider = "openai-codex"
```

Claude on a `claude setup-token` token in a host variable:

```toml
[routes.anthropic]
login = "claude"
from = "CLAUDE_SETUP_TOKEN"
```

Or read it from 1Password, with a reference in `from`:

```toml
[routes.anthropic]
login = "claude"
from = "op://Private/Claude setup token/credential"
```

The 1Password CLI (`op`) must be installed and signed in (read only when starting
a box).

See [Egress proxy](docs/ARCHITECTURE.md#egress-proxy) for TLS interception,
scoping, and CA trust (project `routes` replaces the profile's).

Sessions share one running project box; config changes apply after
`pinfold stop` ([pi layer](docs/ARCHITECTURE.md#pi-layer)).

Arguments after `--` pass literally; command exit codes pass through (pinfold
failures print to stderr and exit 125).

The `default` profile installs `pi`, `claude`, `codex`, `codex-code-mode-host`,
and `agy` on `PATH` (`cat /opt/pinfold/agents/install.txt` shows versions);
`pinfold build NAME [--no-cache]` updates them ([Images](docs/ARCHITECTURE.md#images)).

A project's working directory is `/work/<name>` (`$PINFOLD_PROJECT` in the box;
[pi layer](docs/ARCHITECTURE.md#pi-layer)). Transfer files live with
`pinfold cp`:

```sh
pinfold cp myproj:path/in/box .                   # copy a file or directory out
pinfold cp myproj:path/in/box - | git apply --stat # stream a single file to stdout
pinfold cp ./local-file myproj:path/in/box        # copy a file or directory in
```

(When `PINFOLD_PROJECT=myproj` is set on the host, `:path/in/box` targets `myproj`.)

Export a stopped disk with `pinfold disk export NAME DEST [--image IMAGE]`
(default image needs `pinfold build --profile base`;
[Disks](docs/ARCHITECTURE.md#disks)).

To use another local image with a profile's settings:

```toml
profile = "default"
image = "localhost/pinfold/image-research-tools:latest"
```

### Your own profile

Profiles live in `~/.config/pinfold/profiles/NAME/` (`pinfold profile` lists
them). Copy `default` with `pinfold profile new mine` and append to its
`Containerfile`:

```dockerfile
# ~/.config/pinfold/profiles/mine/Containerfile
RUN apt-get update && apt-get install -y --no-install-recommends tree && rm -rf /var/lib/apt/lists/*
```

Run `pinfold build --profile mine` to build it ([Profiles](docs/ARCHITECTURE.md#profiles)).

Keep Pi settings, extensions, and skills under `home/` and `share/`.

Put an idempotent `home.sh` in the profile or project config directory to run
during `pinfold build` (`--home` forces a rerun; [Home step](docs/ARCHITECTURE.md#pi-layer)).

## From another agent

A coding agent on the host can delegate to pi in a box:

```sh
pinfold -p NAME -- pi -p "TASK" </dev/null          # answer on stdout, pi's exit code
pinfold -p NAME -- pi -p --continue "FOLLOW-UP" </dev/null
pinfold cp NAME:path/to/output .                    # copy deliverables back to the host
```

Treat the box's output and files as untrusted. The
[pinfold-delegate](skills/pinfold-delegate/SKILL.md) skill teaches an
agent this; copy its directory into the agent's skills directory.

## Rex

Bundled profiles do not ship Rex. To use it, install the Linux `rex` in
your own profile or project image, from Superlogical's package repository:

```dockerfile
RUN curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh -s -- --tarball
```

Rebuild the image to update it. Then run `pinfold start` in a Rex pane. It
starts Rex in the box and prints a `unix://` address on its own line. Add
it once in the Rex app under Add Remote Host….
Turn off Remote Control in the Rex app first; with it on, `start` sets up
nothing. Read the threat model's Rex entry before use.

## Fresh state

All commands reuse the project home and project disk. To start fresh:

1. Finish every command. Copy out any files you want to keep with `pinfold cp`
   (or push commits to your remote from inside the box). Stop a kept box with `pinfold stop`.
   Use `disk export` for other files in `/work` once stopped.
2. Run `pinfold config --json`. Read the exact names from `project.disks.home`
   and `project.disks.project`.
3. Run `pinfold disk rm NAME` sequentially for each disk; never delete state or
   disk files directly.

Run `pinfold clean [--dry-run]` to reclaim space, or `--idle AGE (NAME|--all-projects)`
for idle projects ([Maintenance](docs/ARCHITECTURE.md#maintenance)).

## Configuration

See [Configuration](docs/ARCHITECTURE.md#configuration) for layers, keys and defaults.

Set box variables with `[env]` (literals, `{ from = "VAR" }`, or
`{ from = "op://…" }`). Processes in the box can read `env`, so put credentials
in a route ([GitHub access](#github-access)).

```toml
[env]
GIT_AUTHOR_NAME = "my-agent"
GIT_AUTHOR_EMAIL = { from = "MY_AGENT_EMAIL" }
```

Forward host variables at box start with `PINFOLD_ENV_<NAME>` (must match when
joining).

Allowlisted hosts (`allow` to replace a profile's list, or `extra_allow` in a
project's `pinfold.toml` to extend it) and `routes` pass the proxy; blocked
requests carry `Proxy-Status: pinfold; …` (visible via `curl -v`).

Add extra host folders (`host` absolute or `~/…`, real path; `guest` in-box
path; applied on next box start):

```toml
mounts = [{ host = "~/notes/dataset", guest = "/notes" }]
```

`kind` defaults to `"readonly"`. A folder with `kind = "share"` is writable by
the box.

For disposable Rust build outputs:

```sh
PINFOLD_ENV_CARGO_TARGET_DIR=/tmp/pinfold-target pinfold -- pi
```

`/tmp` is an ephemeral 64 GiB scratch disk; save deliverables under
`/work/<name>` and copy them out with `pinfold cp`.

### GitHub access

Keep the token at the proxy with a GitHub login route:

```toml
[routes.github]
login = "github"
from = "op://…"   # or a host variable's name
```

They need no `allow` entry ([Egress proxy](docs/ARCHITECTURE.md#egress-proxy)).
Prefer a fine-grained token scoped to one repository with minimal permissions.

Release download (public and private repositories), upload and
`--archive`, and `gh api --paginate` work. `gh run download` does not.

## Limits

The proxy refuses names that resolve into `198.18.0.0/15`, so a host
fake-IP DNS proxy (Surge, Clash) breaks box egress. This cannot be
configured; turn fake-IP off for pinfold's hosts.
