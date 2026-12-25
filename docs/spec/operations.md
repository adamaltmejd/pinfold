# Operations

Owns maintenance, cleanup, project removal, project locks, the update notice, and pinned host and guest artifacts. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Maintenance

pinfold removes only `dev.pinfold.*` images and boxes, and state under its own directories. A project's configuration is the user's; nothing removes it. Disks go only via `rm` and `disk rm`; a project home's caches sit inside its disk and are not cleaned.

### Automatic pruning

Automatic passes never prompt:

- **After a build:** Keep only the newest build per repository (profile, project, agent, or caller image name), ordered by tag. Remove older builds' tags; an image goes with its last tag, along with its dangling layers. An image a box still uses keeps its last tag and pins only itself; usage is read from every box claim, including dead owners'. A caller build created in the last hour stays so the ref named by its `built` line can still start; past the hour, the newest-build rule applies.
- **Daily pass:** Runs at most once a day at the start of a working command. It prunes leftover sockets named by no claim, builds older than each repository's newest (the after-build rule, applied even when no build follows), and inactive runs' records (below).
  - **Skipped by:** `--version`, `--help`, `doctor`, `config`, `cp`, `events`, `list`, `stat`, `profile`, `profile list`, `box list`, `box down`, `box inspect`, `box stat`, `box cp`, `clean`, `rm`, `stop`, and the private owner entrypoint.
  - **`box up`:** Runs after admission, before startup preparation; an admission refusal runs no pass.
  - **Project commands:** Defer until their session lease has ended.
  - **`start`:** Runs after keep is committed, without a client lease.
  - Signal handlers are installed before deferred maintenance.

### Run record retention and quota

A run is inactive when its generation owns no lifetime lock. An inactive run's directory is removed when its newest file is older than 14 days. Then, while inactive runs together exceed 128 MiB, the oldest is removed first, so the quota can remove an egress log before 14 days. A live run's records are never removed or truncated.

### `image rm`, `clean` and `rm`

`pinfold image rm NAME` retires a caller image name by removing every tag of `NAME`, regardless of age, and no other name's ([images.md](images.md#caller-images-image-build-and-image-rm)).

`pinfold clean [--dry-run]` lists sizes, then removes:

- Everything automatic, immediately, plus every dead owner's claim that no VM holds. The next build also retires a dead build's; `box down NAME` retires one box's.
- Artifact `<name>/<version>` directories that this binary does not pin, and `init/<sha256>` directories of other builds' inits. Another installed version may pin them, so the daily pass leaves them, and `clean` keeps them all while a box of its state root starts, a disk of it is resized, or a build of its cache root runs. A started VM needs none of them, though its box's owner uses the Codex helper again at each token refresh. A version whose artifact is gone installs it again on its next use.
- The unused build cache, every builder root's, so also one another installed version uses (only exclusively claimed, idle, owned builder caches; the daily pass never removes one), and each image directory in pinfold's `images/` store not named by the catalog and held by no image lease.
- Every tag of a profile, project, or agent image whose source is gone (an agent image's source is the image beneath it), honoring the in-use rule: a profile with no directory under the configuration root and no built-in of its name; a project with no directory under the state root's `projects/` (created by its first start or home step). Sources are judged under the invoking roots. A project's images go under exclusive ownership, with its state's absence rechecked. A project built but never run has no state, so its images go too. Never automatic.

`clean` then measures again and reports what it freed, in total and per category. Image bytes are not among those categories. Run records are a category of their own. `--dry-run` only lists sizes and what `clean` would remove.

`pinfold rm NAME [--yes]` deletes one project's home and project disks, images, and state directory. Without `NAME` or `-p NAME` it refuses `project-required`; `PINFOLD_PROJECT` is not used.

- It holds the project's exclusive ownership throughout, including while it asks. It refuses `project-in-use` while a box or command of the project runs or starts, the home step runs, or a claim or VM (`disk export`'s included) holds either disk, and checks the disks again after the answer. A dead owner's claim is first retired as `stop` does, which fails while a VM holds its images.
- It lists each disk, each image by its tags, and the state with their sizes, then asks on the terminal, where only `y` or `yes` agrees. Without a terminal it refuses `confirmation-required` unless `--yes` is given. Only listed images go; a later `clean` removes one built meanwhile. A project with nothing to remove exits `0`.
- Before deleting, it durably marks the state directory. Then go the disks, durably, the images, and last the state directory with the mark. While the mark stands, starts and home steps refuse `project-removing`, so an interrupted `rm` never leaves one disk to run beside a new partner; running `rm` again finishes it.
- An image a box uses keeps its last tag; a later `clean` removes it.

### `doctor` disk use

`doctor` shows disk use per category and suggests `clean --dry-run` above 20 GiB. It also warns of [low host space](storage.md#low-host-space). It runs no maintenance and changes no pinfold state or artifacts. It reports allocated backing-file bytes without booting or reading a cache filesystem; catalog inspection needs no runtime. Failed preflight reports each missing host requirement's token ([runtime.md](runtime.md)).

### Project ownership locks

A launch holds shared project ownership from before its box starts through teardown. Deleting project state or caches requires exclusive project ownership and fresh eligibility checks while holding it; a cleanup measurement does not authorize a later deletion.

A detached owner's box holds shared project-maintenance ownership through teardown, including while kept without clients, so `rm` refuses its project. Completed teardown releases it before the owner releases its name or acknowledges teardown.

## Updates

Releases install and upgrade with Homebrew. A project start whose executable changed version after its client began refuses as `executable-replaced`; rerun it.

Before interactive `pinfold -- CMD` launches (stdin, stdout, and stderr all terminals), pinfold checks at most once per 24 hours and prints an update notice naming `brew upgrade pinfold` on stderr. The request has a 1-second total timeout. Failed checks are silent and count toward the interval. Top-level help and version, development builds, and noninteractive commands do not check.

Each such launch also compares all bundled profiles against their last observed fingerprint. Changes print `bundled-profiles-changed` once, independently of the network interval. No history creates a silent baseline. Saved project settings and user profiles are preserved. `PINFOLD_NO_UPDATE_CHECK=1` disables both the update check and the `bundled-profiles-changed` notice.

## Pinned artifacts

Image agents report their own versions ([images.md](images.md#agent-stage)). The host Codex authentication helper is the only agent pin; it never enters a box.

### Publishing

The guest kernel and the builder root are each built and published by their own workflow, dispatched by hand on the pull request's branch. The digest is then committed to the same pull request, so the suite tests the artifact before the change merges. Only a reviewed pin with its digest makes pinfold use an artifact. A published artifact is a prerelease and is never replaced; one that no pin names is unused.

GitHub lets a workflow publish only a commit whose workflow files match `main`'s. Rebase the branch first; a workflow edit merges in an earlier pull request.

### Shared downloader

Artifact downloads and the release check share a bounded HTTPS-only downloader. It ignores curl configuration, rejects HTTP redirects, caps artifact transfers at 512 MiB and 5 minutes, and checks SHA-256 before installation. Cancellation kills and reaps the transfer before startup cleanup.

### Pin files and embedded init

- **`crates/pinfold/host-helper.toml`:** Embedded at build time. Pins the Codex host helper (`codex-app-server`): its version and `darwin-arm64` asset. Installed into `~/.cache/pinfold/artifacts/codex/<version>/host-darwin-arm64/` on the first `up` with a `codex` or pi `openai-codex` login route. A missing recorded file reinstalls it; a checksum mismatch fails the login.
- **`crates/pinfold/vmm.toml`:** Pins the `darwin-arm64` Linux guest kernel, verified against its pinned digest. Built by `guest-kernel/` from a pinned kernel.org stable release verified against kernel.org's signature, without vsock loopback, with virtio-fs for shares, and with its config at `/proc/config.gz`. Installed into `~/.cache/pinfold/artifacts/vmm/<version>/darwin-arm64/` on the first `up`.
- **`crates/pinfold/builder.toml`:** Embeds the published archive URL and reviewed archive, raw-root, and recipe identities. `builder-root/` builds the `darwin-arm64` Linux guest bootstrap (see its README) with pinned `e2fsprogs` and `xfsprogs`; the `.tar.gz` holds only the 512 MiB read-only ext4 root (`root.ext4`). Pinfold acquires the archive over HTTPS into install staging. When the offline archive cache `~/.cache/pinfold/artifacts/builder/<archive-sha256>/` contains the archive, it is copied into staging instead. Either way, the archive is bounded to its pinned size. Acquisition, verification, and installation share one cancellable 300-second deadline. Installation verifies the staged archive's pinned size and SHA-256 before streaming only `root.ext4` and atomically publishing the complete `darwin-arm64/` install. The raw-root size and SHA-256 are verified before publication and before use (once per build transaction or standalone formatter run); a mismatch fails with `builder-integrity`.
- **Embedded init:** Not an artifact; always comes from the CLI's own build. The CLI writes its embedded `aarch64` Linux guest init to the cache once as `/init` in an initramfs, and boots every VM from it through VZ's Linux boot loader. Its root disk is its first block device.
