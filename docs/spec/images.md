# Images and profiles

Owns image selection, managed and caller builds, the agent stage, image preparation VMs, the OCI catalog, leases, and profiles. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Image selection and building

An image is a toolchain. A project selects, in order:

1. An explicit `image`
2. The project's `Containerfile`
3. The selected profile's `Containerfile`
4. `base`'s `Containerfile` ([Profiles](#profiles))

A selected recipe's image launches as its agent image ([Agent stage](#agent-stage)); an explicit image launches as it is. An explicit `image` overrides a profile recipe. These conflicts refuse before state is created:

- Explicit `image` and a project `Containerfile` together (after layering): `image-source-conflict`.
- No image source: `image-source-missing`.
- Empty `image`: `image-invalid`.

Explicit images resolve locally. A project launch (`-- CMD` or `start`) checks local image availability before recording project state and never builds or pulls an image itself; a confirmed managed build pulls its recipe's external base.

### Building and interactive prompt

- **Missing managed image on launch:** When starting a new box with interactive I/O ([projects.md](projects.md#configuration)), `pinfold -- CMD`, and `pinfold start` right after its first-run setup, offer to build a missing managed image. Confirmation runs `pinfold build` in the project (including its home step, stdout discarded) and retries admission with the original argv. Declining exits `125`. A failed build exits without running `CMD`. Without interactive I/O, a missing managed image refuses and names `pinfold build`. A missing explicit image names the image and requires local preparation.
- **`pinfold build`:** Builds the selected recipe and its agent image, then prints the agent image's ref. An explicit `image` refuses as `image-no-recipe`.
- **`pinfold build --profile NAME`:** Builds that profile's image and its agent image, or refuses as `image-no-recipe` when neither it nor `base` has a `Containerfile`. Runs no home step and refuses `--home`.
- **Context and cache:** A profile or project build gets an empty context: the `Containerfile` alone, plus a profile's `share/` files. Other files enter via `ADD --checksum` or from the profile image. Recipe steps use the layer cache. Without `--no-cache`, a managed build reuses any `base`, profile, or project image whose `:latest` matches its recipe hash and base image id (and has a complete converted root, when that stage converts one). It rebuilds in order from the first missing or outdated stage (`base`, then selected profile, then project) and always builds the agent stage last (when the selected profile has an agent recipe) so `PINFOLD_AGENT_RESOLVE` reruns. `--no-cache` forces every recipe in the managed build to run in full. Launch never installs agents.
- **Partial publication:** Each image's publication is a separate operation, so a failed build may leave successfully rebuilt images beneath it published. Stderr names each image as it is reused or its build starts; those named before the failed one remain published.

### Names and labels

A repository has one name, `<repo>:latest`, which points to one image id. A build moves it; the image it pointed to before is deleted once nothing uses it ([operations.md](operations.md#automatic-pruning)). A caller build whose layers and labels are unchanged returns the existing image, even under another name.

Every build sets `dev.pinfold.profile`, `dev.pinfold.project`, and `dev.pinfold.base` (empty when not its own):

| Build | Repository | `profile` | `project` | `base` |
|---|---|---|---|---|
| profile | `localhost/pinfold/profile-<name>` | `<name>` | | `base`'s image id; empty for `base` itself |
| project | `localhost/pinfold/project-<name>` | | `<name>` | selected profile's image id, or `base`'s when the profile has no recipe; empty when neither has one |
| agent | `localhost/pinfold/agents-<stem>` (`<stem>` is the image beneath's repository after `localhost/pinfold/`) | that image's | that image's | that image's id |
| caller | `localhost/pinfold/image-<NAME>` | | | |

### Freshness

Profile, project, and agent images record their recipe's SHA-256 as `dev.pinfold.containerfile-sha256`: the `Containerfile` the build runs (including steps pinfold appends), or for a profile with `share/` files, that `Containerfile` and those files together.

Before a project-command launch and in `doctor`, changed or unrecorded recipe inputs emit an `image-outdated` hint naming `pinfold build`. Both check every image beneath the agent image the same way, even before it is rebuilt. An image whose recorded base differs from the id of the image it now builds on, or that records a base when there is none, also emits `image-outdated`. Explicit images get no freshness hints. Hints never refuse launch. Home settings are not image inputs.

### Caller images (`image build` and `image rm`)

```
pinfold image build NAME --containerfile PATH --context DIR [--label KEY=VALUE]… [--no-cache] [--json]
pinfold image rm NAME [--json]
```

`pinfold image build` builds a caller image from a context directory the caller vouches for (as it vouches for its mounts): no project and no project configuration. The `Containerfile` may lie outside the context. `NAME` is validated like a profile name. A box spec's `image` may be the name or an image id. Caller `--label` entries are applied; none may start with `dev.pinfold.`.

Build progress goes to stderr. The default report names the resulting image. With `--json`, image operations print:

- **Success (exit `0`):**

  ```json
  {"event":"built","image":NAME,"ref":ID,"latest":"localhost/pinfold/image-<NAME>:latest","id":ID,"labels":{…}}
  ```

  `id` is the runnable OCI manifest SHA-256, matching the `image.id` reported by `ready` and `list` (the converter recipe and raw-root hash are separate). `labels` is every label the build put on the image.

- **Build failure (exit `1`):** Last 40 lines of builder output, bounded to 64 KiB even for an unterminated line:

  ```json
  {"event":"failed","image":NAME,"log":[LINE,…]}
  ```

- **Refusal before build (exit `1`, builds nothing):** Bad name or argument, missing context or `Containerfile`, `dev.pinfold.` label, or missing runtime. `image` is `null` when no name was given:

  ```json
  {"event":"refused","image":NAME,"reason":"spec"|"runtime","detail":TEXT}
  ```

- **`pinfold image rm NAME` (exit `0`):** Retires a caller image name ([operations.md](operations.md#maintenance)) and reports removed and in-use ids. A bad name is refused as `spec` like a build's:

  ```json
  {"event":"removed","image":NAME,"ids":[ID,…],"in_use":[ID,…]}
  ```

## Agent stage

The agent stage installs agents on a selected recipe's image as a build of its own: its own job, deadline, and publication. It is the last build of every managed build whose selected profile has an `agents/Containerfile`. There is no fallback: without that file there is no agent stage, the selected recipe's image launches as it is, and references to the agent image in this spec name that image.

The agent build gets an empty context (the recipe alone) and two build arguments:

- `PINFOLD_BASE`: the name of the image beneath, which the recipe's last stage builds `FROM`.
- `PINFOLD_AGENT_RESOLVE`: new on every build. A stage declaring it reruns on every build; other stages use the layer cache.

pinfold does not read `FROM` and records the image beneath as the base regardless of what `FROM` names.

## Image preparation

Image preparation is a separate internal role, never a box-spec option. Always-applied controls ([ARCHITECTURE.md#always-applied](../ARCHITECTURE.md#always-applied)), outer VMM confinement (Apple's sandboxed Virtualization service), parent lifetime, and vsock controls stay exact.

The trusted guest service stays root with capability bound `0xa82425fb` (mount included) and `no_new_privs`. `RUN` uses pinned BuildKit's ordinary OCI capabilities without `SYS_ADMIN`; user namespaces and insecure entitlements are disabled. There is no NIC or direct route.

Only the pinned immutable bootstrap, this binary's init (an initramfs), host-written read-only inputs, and owned writable storage attach. No host bind, agent home, host auth, registry credential, agent disk, or unrelated device enters any role, except as the formatter rules allow below.

### Roles and lifecycle

- **Builder:** Exclusively owns one version-keyed cache, a 24 GiB disk that also holds the build's OCI export. On start, BuildKit garbage collection trims the cache to 8 GiB. A build works on an APFS clone of the cache, synced and renamed over it only after clean teardown, so interrupted work leaves the cache as it was. Before that teardown init runs `FITRIM` on it (free extents of at least 1 MiB), so the cache file shrinks with its contents. A cache root not on APFS refuses. The next build on that cache root retires a dead build's claim and clone ([runtime.md#lifecycle](runtime.md#lifecycle)), and refuses as `builder-in-use` while another build owns the cache or a VM of the dead one may live.
- **Converter:** Receives a fresh 24 GiB work disk and never attaches the builder cache. It receives only the host's validated read-only OCI layout, has no egress, and flattens with pinned BuildKit plus guest `tar` and `mkfs.ext4`. It runs no inherited image trigger and leaves the original OCI configuration unchanged. Ownership, modes, links, whiteouts, capabilities, and ACL metadata in the layout must survive. POSIX ACLs and `user.*` extended attributes set in a `RUN` step never reach the layout: BuildKit's exporter drops them, as with Docker. The host receives the raw root as opaque bounded hashed bytes and reuses only a completed root whose manifest, converter recipe, and size match. The converter recipe is the builder bootstrap pin, the guest kernel pin, and a version of the conversion, bumped by hand when an image should convert to a different root.
- **Formatter:** Creates the ext4 images used by image preparation, and creates `/tmp` images and disks and grows disks ([storage.md](storage.md)). It runs only pinfold's init and the builder root's `mkfs.ext4`, `mkfs.xfs`, and `xfs_growfs`, with no workload. It has no network device, no proxy, and no egress, and uses the converter's teardown. Its attachments are exclusively the builder root read-only and one disk (its only writable attachment, which may be an agent disk); its entropy device is a device, not an attachment. A host tree reaches it only as an image-preparation input (builder context and local bases, or converter OCI layout) using the copy-stream format, over a vsock connection opened by the owner; no host bind or virtio-fs input attaches. Init formats the disk, mounts it, removes ext4's empty `lost+found` (or gives a disk's root to the user), writes the input stream (refusing any entry below a symlink the stream created), then syncs and unmounts before its terminal frame.

The owner stops a job VM through VZ once it receives the final output frame (without waiting for the guest to close the connection) and waits for VZ's stopped state before releasing ownership. A job VM keeps its boot listener for its life: a second boot connection before the owner's stop is treated as a guest restart, and the owner stops the VM and fails the job. Job init sends its terminal frame only after a successful sync and unmount of every writable disk, then waits for the owner to stop the VM rather than exiting. A builder or converter job has a 30-minute deadline: a guard against a hung job, not a budget. A failed recipe's completed steps stay in the cache after clean teardown. Completed images survive the cache's removal.

### Build proxy

The builder daemon and `RUN` reach the network only through the build's own proxy: the egress proxy's code ([proxy.md](proxy.md)) with no allowlist, routes, or log. It allows any host name while enforcing every other proxy rule (ports, SNI, framing, and refused addresses with their stable reasons). Only a build starts it; no box spec or configuration selects it. An image build writes no run record. No credential value enters argv or a file.

### Frozen inputs and job policy

Caller context, recipe, and local bases are frozen on one read-only input disk before the builder VM starts. The builder guest uses pinned BuildKit's native Dockerfile frontend; `#syntax` cannot select another. The host leases and supplies every local image whose reference the recipe spells out, and a managed build's base. It parses no Dockerfile: an unused base costs only its copy, and a source policy refuses any other managed-image reference (such as one the recipe assembles from pieces, or a base's `ONBUILD` names) instead of pulling it from a registry.

A managed build binds its base's reference to the image id the host resolved (`dev.pinfold.base`), so a name that moves is never followed; a missing base refuses as `image-base-changed`.

### Untrusted guest output and size caps

Guest output is untrusted. The host never extracts a guest archive and never reads or mounts a guest-writable disk (it may read the formatter's output above). It ignores all guest path, owner, and link metadata, and validates sizes, hashes, media types, `linux/arm64` config, expected labels, and the complete local descriptor graph.

Each output frame declares only a size, and for a blob its name. The host hashes every byte received, verifies each blob against its name, and records its own hash of the raw root. No external descriptor URL or unreferenced object is admitted. Exactly one direct runnable manifest is admitted; attachments, attestation manifests, nested indexes, and unsupported media are refused.

Size caps (snapshot accounting includes filesystem allocation and directory overhead):

| Artifact | Cap |
|---|---|
| Builder cache disk | 24 GiB (trimmed to 8 GiB on start) |
| Converter work disk | 24 GiB |
| Completed raw root | 8 GiB |
| Admitted image aggregate OCI payload | 4 GiB |
| Local-base payloads combined | 4 GiB |
| Caller context | 512 MiB |

### OCI catalog and leases

The image cache lives at `$XDG_CACHE_HOME/pinfold/images/`. `catalog.json` maps refs to immutable manifests and records labels, config environment, and (for converted images) completed root derivation. There is no registry or resident daemon.

Immutable OCI objects and, when converted, the completed root are published before one atomic catalog generation moves the name. Intermediate managed stages beneath a later stage publish only their verified OCI layout without converting an ext4 root; `base`, the final stage, and caller images convert. Republishing an existing manifest without conversion preserves its recorded root.

The catalog rename commits the build. Before it, failure, truncation, deadline, or interruption leaves the name where it was. After it, late stop, durability, or cleanup errors do not change the successful outcome, though durability and cleanup problems are reported.

Running-image and build-input leases prevent removal during concurrent `clean`, `rm`, or publication. Starting a prepared image reads only the catalog, completed root, and config, and works with the builder absent. Start requires a converted root (`image-missing` when absent) and checks that the root is a regular file of the recorded size. Layouts and roots are hashed as they are received and never again. A build reconverts a stored root that is missing or not of its recorded size, and BuildKit refuses a damaged base layer it has to read. A base whose stored layout is missing refuses as `image-missing` and names the image and its repair. Changed bytes in a stored root go unnoticed. `--no-cache` replaces both where it gives the image a new id, as any `RUN` does. A build always publishes the bytes it received, also over a stored copy of the same image.

## Profiles

```text
~/.config/pinfold/profiles/<name>/
  pinfold.toml    config defaults (projects.md#configuration)
  Containerfile   optional image recipe
  home/           seeds for $HOME, and the home step's data
  share/          built into its image at /opt/pinfold/profile
  agents/         optional agent recipe, agents/Containerfile
  home.sh         optional home script (projects.md#project-layer)
```

- **Built-ins:** `base` and `default` are built into the binary from `profile/`. `base` is the toolchain beneath every profile: Debian, the box user, and shell setup, with no agents, agent seeds, or allowlist. `default` builds on `base` and adds the agents' home seeds, its `share/`, `agents/Containerfile`, and the agents' hosts as its `allow` (`profile/default/pinfold.toml`). A user profile with the same name replaces the entire built-in; a user `base` becomes what every other profile builds on.
- **Completeness:** Each profile's `pinfold.toml`, `home/`, `share/`, `agents/`, and `home.sh` are its own. Nothing from `base` or another profile applies with them, except `base`'s image for a profile without a `Containerfile`.
- **Inheritance:** Every profile except `base` builds on `base`. Its `Containerfile` `FROM`s `base`'s stable ref; pinfold does not read `FROM` and builds `base` beneath it, recording `base` as its base regardless. A profile without a `Containerfile` uses `base`'s image (including `/opt/pinfold/profile`) and has no agent stage. A profile with a `Containerfile` when `base` has none refuses as `profile`. A profile with no recipe when `base` also has none requires an explicit `image` or, for project commands, a project recipe; otherwise core refuses as `profile` with `image-source-missing`.
- **`share/`:** A profile's `share/` files (bytes and executable bit) are the last step of its image build. They replace whatever `/opt/pinfold/profile` held in the base image, so a built profile without `share/` leaves it empty. A profile with `share/` files and no `Containerfile` refuses as `profile`, and so does one with `agents/Containerfile` and no `Containerfile`. An explicit `image` carries no profile share.
- **`home/` seeds:** Require `$HOME` on a writable disk, with no mount between them and no share where a seed would land, or start is refused. `default` seeds missing-only home defaults: `~/.claude.json` onboarding and `/work` trust state, `.claude/rules/pinfold.md`, Codex `developer_instructions` in `.codex/config.toml`, Antigravity's `.gemini/antigravity-cli/settings.json` and `.gemini/config/rules/pinfold.md`, and `operating-context.ts` in `share/` for Pi. It leaves `.claude/CLAUDE.md`, `.codex/AGENTS.md`, `.pi/agent/AGENTS.md`, `.gemini/AGENTS.md`, and `.gemini/GEMINI.md` free.
- **Commands:** `pinfold profile new NAME [--from PROFILE]` writes a copy of `default` (including `agents/Containerfile` and any `home.sh`) or of `PROFILE`. `pinfold profile` (or `profile list`) lists every profile (editable directory or built-in) and, in a configured project, marks the selected one.
