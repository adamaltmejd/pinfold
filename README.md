# pinfold

Run a coding agent in a disposable micro-VM on macOS (Apple
Virtualization.framework). By default a project shares your folder with
the box, `.git` included, so the agent commits with ordinary Git; you can
also choose a private disk that starts empty.
Network egress goes through an allowlisting proxy.

- **Interactive:** `pinfold -- pi`, `pinfold -- claude`, `pinfold -- codex`, `pinfold -- agy` or `pinfold -- sh`.
- **From another agent:** `pinfold -- pi -p` (see below).
- Spec: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

With a share, the box can delete or corrupt shared files and Git history,
and host tools can run box-written content, Git hooks and configuration
included. See [Mounts](docs/ARCHITECTURE.md#mounts),
[Terms](docs/ARCHITECTURE.md#terms) and the
[threat model](docs/ARCHITECTURE.md#threat-model).

## Requirements

- macOS 26+, Apple silicon; the state root must be on APFS.
- A disk project's Git remote expects host Git 2.29 or later.

## Install

Download the macOS (Apple silicon) binary and `SHA256SUMS` from the release page, verify, and install:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-aarch64-apple-darwin ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold
```

`git-remote-pinfold` is a disk project's Git remote (below); Git finds it
on PATH. `pinfold update` and a disk project's first-run setup also create
it when missing.

Upgrade with `pinfold update` (close active boxes first;
`PINFOLD_NO_UPDATE_CHECK=1` disables daily update and bundled-profile notices;
[Updates](docs/ARCHITECTURE.md#updates)). `--check` only reports the latest
release.

The binary is not notarized. Clear a browser download's quarantine
with `xattr -d com.apple.quarantine pinfold-*`.

Or build from a checkout (`rust-toolchain.toml` pins the toolchain; needs
`zig` and `cargo-zigbuild` via `cargo install cargo-zigbuild` to cross-build
the embedded Linux guest init):

```sh
mkdir -p ~/.local/bin
rustup target add aarch64-unknown-linux-musl
cargo build --release
scripts/sign.sh target/release/pinfold
install -m 0755 target/release/pinfold ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold
```

## First run

Start Pi from your project folder.

```sh
pinfold -- pi
```

On the first interactive `pinfold -- CMD` or `pinfold start`, choose a
profile (unless `PINFOLD_PROFILE` is set) and mount (`share` or `disk`),
then confirm. If the managed image is missing, pinfold offers to run
`pinfold build` (needs network), then continues; an explicit `image`
must exist locally. Rebuild with `pinfold build` on `image-outdated`.

Inspect state and commands with `pinfold`, `pinfold config`, `pinfold events`,
`pinfold stat`, `pinfold doctor`, and `pinfold --help`.

For scripts, prepare the project first with `pinfold config edit` and
`pinfold build`. `config edit` opens
`~/.config/pinfold/projects/<id>/pinfold.toml`, created with the default
mount and commented examples when missing. A project recipe is a
`Containerfile` beside it.

Persistent disks (`/home/pinfold`, and `/work` for disk projects) default to `64G`;
configure sizes before creation ([Configuration](docs/ARCHITECTURE.md#configuration))
or manage them with `pinfold disk` ([Disks](docs/ARCHITECTURE.md#disks)).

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
failures exit 125 on stderr).

The `default` profile installs `pi`, `claude`, `codex`, `codex-code-mode-host`,
and `agy` on `PATH` from `agents/Containerfile`; `pinfold build` updates them
while reusing unchanged lower stages (`--no-cache` rebuilds all stages;
[Profiles](docs/ARCHITECTURE.md#profiles)). `cat /opt/pinfold/agents/install.txt`
shows installed versions.

With a share, export `GIT_OPTIONAL_LOCKS=0` in your shell and Git tools, and
avoid index-touching host Git commands (`git diff`, `git add`, `git commit`)
while the box commits ([threat model](docs/ARCHITECTURE.md#threat-model)).
Shares do not cross; for an isolated disk, set in `pinfold.toml`:

```toml
mounts = [{ host = ".", kind = "disk" }]
```

A project disk mounts at `/work` (`/work/<name>`, `$PINFOLD_PROJECT`); only that
folder crosses, and moving or renaming a project creates new disks
([Project mount](docs/ARCHITECTURE.md#pi-layer)). Only committed work crosses (a
WIP commit is enough). After the first start has created the disk:

```sh
git remote add box pinfold::"$(pwd -P)"   # once, at the project root
git push box main                         # a host branch into the box as host/main
git fetch box                             # guest branches as box/*, to merge, and new tags
```

After the first push into a new disk, run `git switch -c main host/main` in the
box ([Git](docs/ARCHITECTURE.md#git)).

Do not use `git pull box`, a refspec such as `git fetch box main:other` or
`--prune`: they let the box's branches reach or delete your refs.

Save a stopped disk with `pinfold disk export NAME DEST [--image IMAGE]` (build
the default image with `pinfold build --profile base`; exported files are
untrusted; [Disks](docs/ARCHITECTURE.md#disks)).

To use another local image with a profile's settings:

```toml
profile = "default"
image = "localhost/pinfold/image-research-tools:latest"
```

### Your own profile

Profiles live in `~/.config/pinfold/profiles/NAME/` (`pinfold profile` lists
them) and do not inherit `base`'s settings or files. Copy `default` with
`pinfold profile new mine` and append to its `Containerfile`:

```dockerfile
# ~/.config/pinfold/profiles/mine/Containerfile
RUN apt-get update && apt-get install -y --no-install-recommends tree && rm -rf /var/lib/apt/lists/*
```

Run `pinfold build --profile mine` to build `base`, `mine`, and
`mine/agents/Containerfile`; `share/` is built into `/opt/pinfold/profile`
([Profiles](docs/ARCHITECTURE.md#profiles)).

Keep Pi settings, extensions, and skills under `home/` and `share/`.

Put an idempotent `home.sh` in the profile or project config directory to run
during `pinfold build` (`--home` forces a rerun; [Home step](docs/ARCHITECTURE.md#pi-layer)).

## From another agent

A coding agent on the host can delegate to pi in a box:

```sh
pinfold -- pi -p "TASK" </dev/null              # answer on stdout, pi's exit code
pinfold -- pi -p --continue "FOLLOW-UP" </dev/null
git fetch box                                 # disk-project branches as box/*
```

Treat the box's output and branches as untrusted. The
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

All commands reuse the project home. Disk projects also reuse a project
disk; shares use host files directly. To start fresh:

1. Finish every command. For a disk Git project, commit guest work you want
   to keep, run `git fetch box`, inspect the commits, then merge or give them a host
   branch to retain them. Stop a kept box with `pinfold stop`.
   Use `disk export` for other files in `/work`, including an explicit disk
   project outside Git. Share edits are already on the host.
2. Run `pinfold config --json`. Read the exact names from `project.disks.home`
   and `project.disks.project` (null for a share).
3. Run `pinfold disk rm NAME` sequentially for each disk; never delete state or
   disk files directly.

Run `pinfold clean [--dry-run]` to reclaim space, or `--idle AGE [--all-projects]`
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

Add extra host folders after the project mount (`host` absolute or `~/…`, real
path outside the project; `guest` in-box path; applied on next box start):

```toml
mounts = [{ host = ".", kind = "share" }, { host = "~/notes/dataset", guest = "/notes" }]
```

A folder with `kind = "share"` is also writable by the box.

For disposable Rust build outputs:

```sh
PINFOLD_ENV_CARGO_TARGET_DIR=/tmp/pinfold-target pinfold -- pi
```

`/tmp` is an ephemeral 64 GiB scratch disk; save deliverables in the project
folder and commit them to cross.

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
