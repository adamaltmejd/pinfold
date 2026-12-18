<p align="center">
  <img src="docs/logo.png" alt="pinfold logo: a wind-up sheep typing on a laptop inside a stone pen" width="220" />
</p>

<h1 align="center">pinfold</h1>

<p align="center">
  <strong>Keep coding agents safely in the fold.</strong><br />
  <em>pin·fold</em> (n.) — a walled enclosure for stray animals; a pound.
</p>

Run coding agents—such as Claude Code, Codex, and Pi—inside isolated Linux micro-VMs on Apple silicon Macs. Give an agent autonomy without handing it your Mac's files, SSH keys, API keys, or unrestricted internet.

Requires macOS 26+ on Apple silicon. No Docker, Podman, or `sudo` is needed—pinfold is a single binary backed by Apple's Virtualization.framework.

## How it works

- **Projects and boxes:** A *project* holds your config and persistent disks (`/home/pinfold` and `/work`). A *box* is the disposable Linux VM that runs it; stopping a box wipes the root filesystem and `/tmp` while keeping your project disks.
- **No direct internet:** Boxes have no network interface other than loopback. Outbound traffic goes through a per-box allowlisting proxy on the host.
- **Credentials stay on the host:** Configure a login or injecting route and the host proxy adds your API key or GitHub token to outbound requests. The secret never enters the VM.
- **Isolated from your Mac:** Projects live inside their own sparse disks (up to 64 GiB each by default; they only consume what you write, and freed space returns on stop). Clone repos inside the box, copy files with `pinfold cp`, or explicitly mount a host folder.

## Install

With [Homebrew](https://brew.sh):

```sh
brew install adamaltmejd/tap/pinfold
```

Or download the `aarch64-apple-darwin` binary and `SHA256SUMS` from [GitHub Releases](https://github.com/adamaltmejd/pinfold/releases), verify, and install:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
mkdir -p ~/.local/bin
install -m 0755 pinfold-*-aarch64-apple-darwin ~/.local/bin/pinfold
```

The binary is ad-hoc signed, not notarized. Clear quarantine after a browser download:

```sh
xattr -d com.apple.quarantine ~/.local/bin/pinfold
```

Upgrade later with `brew upgrade pinfold` (or `pinfold update` for manual installs; `--check` checks without installing—stop running boxes first).

## Quickstart

1. **Create a project and add a credential** (optional—you can also run `/login` inside the box):

   ```sh
   pinfold config edit myproj
   ```

   For example, to reuse your host Codex login and pass a GitHub token from your environment:

   ```toml
   [routes.codex]
   login = "codex"

   [routes.github]
   login = "github"
   from = "GITHUB_TOKEN"
   ```

2. **Start the box and launch an agent:**

   ```sh
   pinfold start myproj
   pinfold -p myproj -- codex
   ```

   On first run, pinfold asks you to pick a profile (`default` includes `claude`, `codex`, `pi`, and `agy`) and builds the Linux image—this requires network access and takes a few minutes the first time. Commands run inside `/work/myproj`.

3. **Work on a repo:**

   Clone your repo inside the box using your GitHub route (and push branches or open PRs as usual), or copy files between your Mac and the running box:

   ```sh
   pinfold -p myproj -- git clone git@github.com:you/your-repo.git .
   pinfold cp ./notes.md myproj:notes.md
   pinfold cp myproj:out/ .
   ```

4. **Stop the box when done:**

   ```sh
   pinfold stop myproj
   ```

Tip: set `PINFOLD_PROJECT=myproj` in a shell to omit `-p myproj` on subsequent commands. Without `pinfold start`, running `pinfold -p myproj -- CMD` starts a box for that command and stops it when it exits.

## Credentials and network access

You can authenticate an agent either by logging in inside the box or by declaring a **login route** in `pinfold.toml`:

| | `/login` in the box | Login route in `routes` |
|---|---|---|
| Where the secret lives | On the project's home disk | On the host; placeholder in the box |
| Can the agent read it? | Yes | Not directly |
| Scope | That project only | Every project using that profile (or that project) |

Anywhere `from` names a secret, pass a host environment variable name (`"VAR"`) or a 1Password reference (`"op://VAULT/ITEM/FIELD"` with `op` signed in). Values are read once at box start.

```toml
# Host Codex login (sign in on the host first)
[routes.codex]
login = "codex"

# Claude setup-token from 1Password
[routes.anthropic]
login = "claude"
from = "op://Private/Claude setup token/credential"

# GitHub token for git and gh
[routes.github]
login = "github"
from = "GITHUB_TOKEN"
```

Pi login routes (`login = "pi"`) also support `provider = "openai-codex"`, `"openrouter"`, `"openai"`, `"anthropic"`, `"anthropic-subscription"`, and `"google"`.

### Allowing extra hosts

Routed hosts are reachable automatically. The `default` profile also allows major LLM provider hosts, `registry.npmjs.org`, and `pi.dev`. Add package registries or APIs with `extra_allow` (use a leading dot to include subdomains):

```toml
extra_allow = [".crates.io", "static.rust-lang.org", "pypi.org"]
```

Blocked requests return `403` with a `Proxy-Status: pinfold` header (`curl -v` shows the reason).

## Files and host folders

- **Copy files (`pinfold cp`):** Requires a running box. Paths on the box side (`myproj:path`) are relative to `/work/myproj`. Use `-f` to overwrite, or `-` on the host side to stream a single file via stdin/stdout.
- **Mount host folders (`mounts`):** Optional, read-only by default. Set `kind = "share"` for writable access (including `.git`):

  ```toml
  mounts = [
    { host = "~/notes/dataset", guest = "/notes" },
    { host = "~/scratch", guest = "/scratch", kind = "share" },
  ]
  ```

  Writable shares let the box modify host files and Git history. Keep them narrow—see [Threat model](docs/spec/threat-model.md).

## Configuration and profiles

Run `pinfold config edit NAME` to edit `~/.config/pinfold/projects/<name>/pinfold.toml`. Settings take effect on the next box start.

```toml
profile = "default"
cpus = 4                  # default: 4
memory = "8G"             # default: 8G
extra_allow = ["pypi.org"]

[env]
CARGO_BUILD_JOBS = "4"    # visible to processes in the box; keep secrets in routes
```

Two profiles are built in: `base` (minimal Debian, no agents or allowlist) and `default` (adds agents and provider hosts). Create a custom profile to install extra packages or share routes across projects:

```sh
pinfold profile new mine
pinfold build --profile mine
```

Custom profiles live in `~/.config/pinfold/profiles/<name>/` (add packages in `Containerfile`, default `$HOME` files in `home/`, and an optional `home.sh` setup script). Rebuild when agents need updating with `pinfold build myproj`. See [Configuration](docs/spec/projects.md#configuration) and [Profiles](docs/spec/images.md#profiles) for all keys and precedence rules.

## Common commands

```sh
pinfold list                              # list projects and status
pinfold start NAME / stop NAME            # start or stop a project box
pinfold -p NAME -- CMD [args...]          # run a command in a box
pinfold cp [-f] SRC DST                   # copy files to/from a running box
pinfold config [NAME] [--json]            # inspect effective settings
pinfold config edit NAME                  # edit a project's pinfold.toml
pinfold build [NAME] [--no-cache]         # build or update a project's image
pinfold events NAME [--follow]            # view egress proxy log
pinfold stat NAME                         # view memory, PIDs, and OOM kills
pinfold disk list|rm|resize|export        # manage persistent project disks
pinfold clean [--dry-run]                 # reclaim unused images and build state
pinfold doctor [NAME]                     # check environment and artifacts
pinfold update [--check]                  # update pinfold
```

Run `pinfold --help` or `pinfold <command> --help` for full usage.

To wipe a project's persistent disks and start fresh, stop the box and remove its disks:

```sh
pinfold stop myproj
pinfold disk rm pin-myproj-home
pinfold disk rm pin-myproj-project
```

## How it compares

| | **pinfold** | **[Docker Sandboxes](https://docs.docker.com/ai/sandboxes/) (`sbx`)** | **[wrap](https://github.com/tobi/wrap)** | **Claude Code / Codex built-in** |
|---|---|---|---|---|
| **Platforms** | macOS 26+ (Apple silicon) | macOS 14+ (Apple silicon), Windows 11, Linux (KVM), cloud | Linux (macOS WIP) | macOS, Linux, Windows |
| **Isolation** | Linux micro-VM (`Virtualization.framework`); single binary | Linux micro-VM (`Hypervisor.framework` / WHP / KVM); standalone CLI | Arch Linux micro-VM | OS-level process sandbox (Seatbelt, bubblewrap/Landlock, restricted tokens); shares host kernel |
| **Workspace default** | Isolated sparse APFS disks; `cp` or explicit `mounts` for host files | Direct read-write mount (optional `--clone` or mountless) | Direct mount of current directory at `/home/user/workspace` | Direct host directory (writes restricted to workspace) |
| **Network** | Loopback-only guest; per-box allowlisting host proxy | Configurable deny/allowlist firewall | Default-deny with hostname allowlist | Disabled or allowlisted for sandboxed commands |
| **Secrets** | Host-side injection via login/proxy routes (env vars or `op://`) | Host-side proxy injects API keys | Host-side header injection with scoped pseudo-tokens | No VM boundary; relies on host/env hygiene |
| **Pick it when…** | You want a single open-source macOS binary with isolated project disks and `Containerfile` profiles | You need a private Docker daemon inside the sandbox, cross-platform, or cloud | You want `cd repo && wrap` on Arch with Linux support | You want zero VM boot overhead and native host tools |

## Advanced

- **Build from source:** Requires `zig` and `cargo install cargo-zigbuild`.
  ```sh
  rustup target add aarch64-unknown-linux-musl
  cargo build --release
  scripts/sign.sh target/release/pinfold
  install -m 0755 target/release/pinfold ~/.local/bin/pinfold
  ```
- **Delegating from another agent:** See [skills/pinfold-delegate/SKILL.md](skills/pinfold-delegate/SKILL.md). Keep the box running (`pinfold start NAME`) if you plan to `pinfold cp` outputs after a command exits.
- **Rex terminal integration:** If you install the Linux Rex server in your profile and run `pinfold start NAME` inside the Mac Rex app (with Remote Control off), pinfold relays the guest session into Rex, where clicking a `localhost` URL forwards it to your Mac browser. See [docs/spec/projects.md#rex-relay](docs/spec/projects.md#rex-relay).
- **Fake-IP DNS proxies:** The proxy blocks destinations in `198.18.0.0/15`. If you use a host fake-IP proxy (such as Surge or Clash), disable fake-IP for pinfold's hosts.
- **State and specification:** Disks and runtime state live under `~/.local/state/pinfold` (requires APFS). For the full specification—including the programmatic `pinfold box` / `pinfold image` interface, disk internals, memory management, threat model, and guarantees—see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
