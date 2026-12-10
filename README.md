# pinfold

Run a coding agent in a disposable micro-VM: Virtualization.framework on
macOS, Firecracker on Linux. By default a macOS project shares your folder with
the box, `.git` included, so the agent commits with ordinary Git. A Linux
project uses a private disk that starts empty (macOS can use one too).
Network egress goes through an allowlisting proxy.

- **Interactive:** `pinfold -- pi`, `pinfold -- claude` or `pinfold -- sh`.
- **From another agent:** `pinfold -- pi -p` (see below).
- Spec: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

With a share, the box can delete or corrupt shared files and Git history,
and host tools can run box-written content, Git hooks and configuration
included. See
[Mounts](docs/ARCHITECTURE.md#mounts) and the
[threat model](docs/ARCHITECTURE.md#threat-model). A linked worktree under
a shared main root uses that root's configuration; external worktrees and
separate Git directories refuse.

## Requirements

| Host | Runtime |
|---|---|
| macOS 26+, Apple silicon | none; the state root must be on APFS |
| Linux x64, kernel 6.10+ | `/dev/kvm` for the user (the `kvm` group), unprivileged user namespaces, Landlock and e2fsprogs |

A disk project's Git remote expects host Git 2.29 or later.

On Ubuntu 24.04+, AppArmor may restrict user namespaces. If a launch is
refused as `runtime` naming `userns-apparmor`, load pinfold's profile
once, as root. It attaches to the path of the executable that prints it,
so run these with the installed binary, and again after moving it:

```sh
pinfold apparmor-profile | sudo tee /etc/apparmor.d/pinfold >/dev/null
sudo apparmor_parser -r /etc/apparmor.d/pinfold
```

## Install

Each release carries a binary per host and `SHA256SUMS`. Download them
from the release page, or on a private repository with
`gh release download v<version> -R <owner>/pinfold`. Then verify and
install. macOS (Apple silicon):

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-aarch64-apple-darwin ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold
```

`git-remote-pinfold` is a disk project's Git remote (below); Git finds it
on PATH. `pinfold update` and a disk project's first-run setup also create
it when missing.

`pinfold update` installs the latest stable release, verified; `--check`
only reports it. Close boxes and other pinfold commands first; the install
directory must be writable. Interactive `pinfold -- CMD` launches show at
most one update notice a day; `PINFOLD_NO_UPDATE_CHECK=1` turns it off.

The macOS binary is not notarized. Clear a browser download's quarantine
with `xattr -d com.apple.quarantine pinfold-*`.

Linux, a static musl binary:

```sh
sha256sum -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-x86_64-unknown-linux-musl ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold
```

Or build from a checkout; `rust-toolchain.toml` pins the toolchain:

```sh
mkdir -p ~/.local/bin

# macOS, with zig and cargo-zigbuild (cargo install cargo-zigbuild)
rustup target add aarch64-unknown-linux-musl
cargo build --release
scripts/sign.sh target/release/pinfold
install -m 0755 target/release/pinfold ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold

# Linux
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
install -m 0755 target/x86_64-unknown-linux-musl/release/pinfold ~/.local/bin/pinfold
ln -sf pinfold ~/.local/bin/git-remote-pinfold
```

## First run

Start Pi from your project folder.

```sh
pinfold -- pi
```

On the first interactive run, of `pinfold -- CMD` or `pinfold start`,
choose the profile and confirm the settings. If your shell sets
`PINFOLD_PROFILE`, that selects the profile. Unset it to choose a
different one. On macOS you also choose how the box sees the folder:
share it (the default), so the box edits it and its Git metadata, or use
an isolated project disk, which starts empty. Linux always uses a project
disk. A project with a settings file gets no setup questions. If
the selected managed image is missing, pinfold offers to run `pinfold
build`, which needs network access, and then starts your command. An explicit `image`
must already be available locally. Rebuild with `pinfold build` if a later
launch reports `image-outdated`.

Run `pinfold config` to see which folder, profile and image the project
uses, `pinfold` for the box status and project settings (before setup, a
preview of what the first run asks to confirm), `pinfold doctor` to check
for problems and `pinfold --help` to list the commands.

For scripts, prepare the project first with `pinfold config edit` and
`pinfold build`. `config edit` opens
`~/.config/pinfold/projects/<id>/pinfold.toml`, created with the default
mount and commented examples when missing. A project recipe is a
`Containerfile` beside it.

Box work runs as your host uid. The project home, `/home/pinfold`, is a
disk that persists; a disk project also keeps a project disk. Each is
created at 64G. Set `home_disk_size = "128G"` or `project_disk_size` (a
whole number and `G`, at least 1G) in the project's configuration before
the disk exists; a disk never grows, and a share has no project disk.
`pinfold disk list` shows sizes and originating folders. `disk rm --all`
removes unattached disks in the current state root.

**Where an agent's login lives.**

| | `/login` in the box | Login route in `routes` |
|---|---|---|
| Credential | On the project's home disk | On the host; the box holds a placeholder |
| Box code can read it | Yes | Not directly; it can use it, and an upstream that echoes it returns it |
| Scope | That project; persists across `stop` | Every project selecting the profile |

Put a login route in the selected profile's `pinfold.toml`. Pi on the host's Codex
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

The 1Password CLI (`op`) must be installed and signed in. Only the launch
that starts the box asks 1Password; a session joining it does not.

Agents reach their real hosts; the proxy terminates TLS there and
adds the host credential, so a key the box sends to that host is
replaced. A box with a login route or an `https` injecting route starts
only if its image has a regular file at
`/etc/ssl/certs/ca-certificates.crt`, which Debian's `ca-certificates`
package provides. Codex uses HTTP, not WebSockets. Launch agents through PATH.
An explicit project `routes` table replaces the profile's routes.

A route grants every process in the box the credential's authority over
its origin, narrowed by optional `methods` and `paths`
([Egress proxy](docs/ARCHITECTURE.md#egress-proxy)).

Each `pinfold -- CMD` starts or joins a session; the box ends when no session, Git crossing or `start`
keep remains, and `pinfold stop` ends everything. Joining keeps the running
policy and credentials; changed host roots or effective configuration refuse as
`config-changed`, so stop the box first.
`pinfold stop NAME` stops another project's box from anywhere, by project
name (its folder's name, sanitised) or id, as bare `pinfold stop` lists them.
A name no running project has, or one two share, exits 125; use the id.

Arguments after `--` pass literally to the command, including `--help`.
Command exit codes pass through; a pinfold failure exits 125. CMD owns
stdout; pinfold diagnostics use stderr.

Add `--json` to `config`, `doctor`, `disk` and `image` for structured output;
`pinfold doctor --artifacts --json` lists artifact pins.

The `default` profile, which a project gets unless it names another,
installs standalone Pi, native Claude and Codex with its code-mode host
on PATH, from its `agents/Containerfile`. `pinfold build` updates them: each build re-resolves stable
releases and rebuilds only the agent image when one changed, or
everything with `--no-cache`. Launch never installs agents. In a running
box, `cat /opt/pinfold/agents/install.txt` shows the installed versions.

`default` seeds `.pi/agent/APPEND_SYSTEM.md`,
`.claude/CLAUDE.md`, `.codex/AGENTS.md` and agent settings, including these
[Pi settings](profile/default/home/.pi/agent/settings.json), into a home only
when missing.

A build's RUN steps reach any host through pinfold's proxy, except IP
literals and names resolving to loopback, private or other local
addresses. Box egress settings do not apply to builds.

For a share, host edits are live and the box stages and commits in the
host's `.git`; a box commit is the host's commit. Host and
box Git at the same moment can lose commits or record files as deleted
(see the threat model). Export `GIT_OPTIONAL_LOCKS=0` in the shell
that runs `pinfold` and in host tools that poll `git status`; unless it is
exactly `0`, `pinfold -- CMD` warns `git-optional-locks` on stderr. It does not cover
host `git diff` or host commits while the box commits. There is no crossing;
the Git remote refuses as `share-no-crossing`. To select disk behavior on
macOS, set this in the project’s configuration:

```toml
mounts = [{ host = ".", kind = "disk" }]
```

A project disk appears in the box at `/work`, with the project at
`/work/<name>`, `<name>` the project folder's name (sanitised); a share appears
at the folder's own path. `$PINFOLD_PROJECT` holds the project's path unless your `env` sets it.
Other repositories you clone into `/work` stay in the box: only the
project crosses, and export, `disk rm` and `clean --idle` take all of `/work`. Rename or
move the project and it is a new project, with new disks.
Only committed work crosses (a WIP commit is enough). After the first
start has created the disk:

```sh
git remote add box pinfold::"$(pwd -P)"   # once, at the project root
git push box main                         # a host branch into the box as host/main
git fetch box                             # guest branches as box/*, to merge, and new tags
```

Crossing never touches a working tree. The first push into a disk
without a repository creates an empty one there. To check a branch out,
run `git switch -c main host/main` in the box. Pushed tags land as the
box's own tags, and `git fetch box` brings its new tags back as yours. A
fetched tag named like a branch makes `git push box BRANCH` ambiguous until
you delete it.

Do not use `git pull box`, a refspec such as `git fetch box main:other` or
`--prune`: they let the box's branches reach or delete your refs.
Without a running box, crossing starts a transient one on the project
disk, without egress.

On Linux a folder outside Git is refused as `not-git`.

To save a stopped disk into a new host directory, run
`pinfold disk export NAME DEST [--image IMAGE]`. It uses the local `base`
profile image unless an image is named; build that image explicitly if absent.
An attached or unclean disk is refused, and an existing destination is never
replaced. Exported files are untrusted: inspect them before opening or
executing them. Symlinks remain symlinks.

To use another local image with a profile's settings:

```toml
profile = "default"
image = "localhost/pinfold/image-research-tools:latest"
```

`image` can also be a profile default; a project `image` overrides it. An
explicit image cannot be combined with a project Containerfile.

### Your own profile

A profile lives in `~/.config/pinfold/profiles/NAME/`. `pinfold profile`
lists every profile and its folder or that it is built in. Every profile
builds on `base`, and is complete: its settings, `home/`, `share/`,
`agents/` and `home.sh` are its own, not added to `base`'s. Start from a copy:
`pinfold profile new mine` copies `default`'s files, its agent recipe
included, to edit. To add a tool, append to the copy's Containerfile:

```dockerfile
# ~/.config/pinfold/profiles/mine/Containerfile
RUN apt-get update && apt-get install -y --no-install-recommends tree && rm -rf /var/lib/apt/lists/*
```

`pinfold build --profile mine` builds `base`, then `mine`, then `mine`'s
agents. A Containerfile that builds on `base`'s image starts
`FROM localhost/pinfold/profile-base:latest`. A profile's
`share/` files are built into its image at `/opt/pinfold/profile`, in
place of `base`'s, so a profile with `share/` files or an
`agents/Containerfile` needs a `Containerfile`; without one a profile
uses `base`'s image, with no agent stage. To install fewer or other agents, edit the profile's
`agents/Containerfile`. A changed
recipe or share file, or a rebuilt `base`, makes the image report
`image-outdated` until rebuilt. A profile named like a built-in replaces
it; a `base` of your own is what every profile builds on.

Keep Pi settings, extensions and skills in their native files under
`home/` and `share/`. Shared files are read-only in the image.

To install user-level tools into the project home, put a `home.sh` in
the profile, or beside the project's Containerfile, or both. `pinfold
build` runs them after the image build, the profile's first, under
`/bin/sh` in a short box on the new image: the project's allowlist, and
no project mount, folders, routes or `env`. The profile's `home/` files
are copied to `/tmp/pinfold-profile-home/` in that box first, so a script
can install settings from them, for example
`cp -R /tmp/pinfold-profile-home/. "$HOME"`. It runs them again only when
a script or the profile's `home/` files change, the home disk is new, a
run failed, or with `pinfold build --home`. A running project box skips the step: stop it and build
again. Write the scripts to be safe to rerun. Starts never run them,
except the build a start offers for a missing image (`pinfold build`); a
failing script fails that start.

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

## Rex on macOS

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
   Use `disk export` for other files in `/work`, including an explicit macOS disk
   project outside Git. Share edits are already on the host.
2. Run `pinfold config --json`. Read the exact names from `project.disks.home`
   and `project.disks.project` (null for a share).
3. Run `pinfold disk rm NAME` for each disk you want to clear. It refuses
   attached disks; the removals are separate operations, so serialize access
   to the project. Never delete state or disk files directly.

`pinfold clean [--dry-run] [--idle AGE [--all-projects]]` runs the automatic
maintenance now and removes the unused build cache, images of profiles whose
directory is gone and images of projects with no state. `--dry-run` previews.
`--idle AGE` (such as `30d`) also removes the current project's state and
disks if idle with no live box; `--all-projects` widens it to every such
project. A project whose checkout moved or was deleted keeps its state and
disks; `--idle AGE --all-projects` removes both, `disk rm` the disks.

## Configuration

See [Configuration](docs/ARCHITECTURE.md#configuration) for layers, keys and defaults.

A profile's `pinfold.toml` or the project's configuration sets the box's
environment with `env`. A literal is plain configuration and shows in
`pinfold config --json`. `from` reads a host variable, or a 1Password
reference (`from = "op://…"`), when the box starts.
Every `env` value is readable by any process in the box, so credentials
belong in a route ([GitHub access](#github-access)).

```toml
[env]
GIT_AUTHOR_NAME = "my-agent"
GIT_AUTHOR_EMAIL = { from = "MY_AGENT_EMAIL" }
```

Layers replace `env` name by name: the project over the profile. A
missing `from` variable refuses the start.

When the box starts, forward host variables with `PINFOLD_ENV_<NAME>`.
It wins over `env`; a session joining the box must hold the same values.

The proxy lets through only the hosts in `allow` and the configured
routes. A request to any other host gets a 403 carrying `Proxy-Status: pinfold`
with the reason; `curl -v` in the box shows it.

To let the box read host files outside the project, such as notes or a
dataset's documentation, add read-only folders after the project mount in
the project's configuration. `host` is absolute or `~/…`, a real path
with no links, outside the project; `guest` is where the box sees it.
The box can read everything in the folder and send it to any allowed
host. A change applies at the next box start. On Linux each start copies
each folder, taking time and host disk space in proportion to its size, and
the project mount is `kind = "disk"`.

```toml
mounts = [{ host = ".", kind = "share" }, { host = "~/notes/dataset", guest = "/notes" }]
```

On macOS a folder with `kind = "share"` is also writable by the box.

For disposable Rust build outputs:

```sh
PINFOLD_ENV_CARGO_TARGET_DIR=/tmp/pinfold-target pinfold -- pi
```

`/tmp` is a 64 GiB scratch disk, empty at each box start and removed
with the box. Save deliverables in the
project’s actual cwd; commit them for disk-project crossing.

### GitHub access

Keep the token at the proxy with a GitHub login route:

```toml
[routes.github]
login = "github"
from = "op://…"   # or a host variable's name
```

The box's `git`, `gh` and `curl` then reach `github.com`,
`api.github.com` and `uploads.github.com` by their real names, and
`git@github.com:` remotes are rewritten to HTTPS. The proxy replaces any
credential the box sends to these hosts with the token. They need no `allow`
entry. The box never holds the token, though an upstream that echoes it
hands it back. Prefer a fine-grained
token scoped to the one repository the box works on, with only the permissions it needs.

Release download (public and private repositories), upload and
`--archive`, and `gh api --paginate` work. `gh run download` does not.
A Java client fails at these hosts.

## Limits

Read the [threat model](docs/ARCHITECTURE.md#threat-model) and [disks](docs/ARCHITECTURE.md#disks) before use.

The proxy refuses names that resolve into `198.18.0.0/15`, so a host
fake-IP DNS proxy (Surge, Clash) breaks box egress. This cannot be
configured; turn fake-IP off for pinfold's hosts.
