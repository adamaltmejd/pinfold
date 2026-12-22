# Operations

Owns maintenance, cleanup, project and executable locks, self-updates, and pinned host and guest artifacts. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Maintenance

pinfold removes only `dev.pinfold.*` images and boxes, and state under its own directories. Each project's state records its last run: its start, and again its teardown. A project's configuration is the user's; nothing removes it. Other disks go only via `disk rm`; a project home's caches sit inside its disk and are not cleaned.

### Automatic pruning

Automatic passes never prompt:

- **After a build:** Keep only the newest build per repository (profile, project, agent, or caller image name), ordered by tag. Remove older builds' tags; an image goes with its last tag, along with its dangling layers. An image a box still uses keeps its last tag and pins only itself; usage is read from every box claim, including dead owners'. A caller build created in the last hour stays so the ref named by its `built` line can still start; past the hour, the newest-build rule applies.
- **Daily pass:** Runs at most once a day at the start of a working command. It prunes leftover sockets named by no claim, artifact `<name>/<version>` directories named by no pin (`init/` aside), builds older than each repository's newest (the after-build rule, applied even when no build follows), and inactive runs' records (below).
  - **Skipped by:** `--version`, `--help`, `doctor`, `config`, `cp`, `events`, `list`, `stat`, `profile`, `profile list`, `update`, `box list`, `box down`, `box inspect`, `box events`, `box stat`, `box prune`, `box cp`, `clean`, `stop`, and the private owner entrypoint.
  - **`box up`:** Runs after admission, before startup preparation; an admission refusal runs no pass.
  - **Project commands:** Defer until their session lease has ended.
  - **`start`:** Runs after keep is committed, without a client lease.
  - Signal handlers are installed before deferred maintenance.

### Run record retention and quota

A run is inactive when its generation owns no lifetime lock. An inactive run's directory is removed when its newest file is older than 14 days. Then, while inactive runs together exceed 128 MiB, the oldest is removed first, so the quota can remove an egress log before 14 days. A live run's records are never removed or truncated.

### `image rm` and `clean`

`pinfold image rm NAME` retires a caller image name by removing every tag of `NAME`, regardless of age, and no other name's ([images.md](images.md#caller-images-image-build-and-image-rm)).

`pinfold clean [--dry-run] [--idle AGE (NAME|--all-projects)]` lists sizes, then removes:

- Everything automatic, immediately, plus every dead owner's claim (as `box prune` does).
- The unused build cache (only an exclusively claimed, idle, owned builder cache), and each image directory in pinfold's `images/` store not named by the catalog and held by no image lease.
- Every tag of a profile, project, or agent image whose source is gone (an agent image's source is the image beneath it), honoring the in-use rule: a profile with no directory under the configuration root and no built-in of its name; a project with no directory under the state root's `projects/` (including one removed by this `clean --idle`). Sources are judged under the invoking roots. A project's images go under exclusive ownership, with its state's absence rechecked. A project built but never run has no state, so its images go too. Never automatic.
- With `--idle AGE` (a whole number followed by `s`, `m`, `h`, or `d`): state and disks of the explicitly named project (`NAME` or `-p NAME`; `PINFOLD_PROJECT` is not used for cleanup) if it has not run for that long, counted from the later of its recorded last run and its disks' last write, so an owner killed before teardown still counts; with `--idle AGE --all-projects`, of every such project. A project's disks are those `disk list` lists with it as origin. Neither removes a project with a live box (whose owner holds its generation's lifetime lock) or with a dead box `clean` failed to remove. For a project with no state, `--idle` removes nothing and says so in one line. The listing names each project it removes. Disks are removed before state; a disk attached to a box, or one `clean` fails to remove, is kept with its project's state, and `clean` reports it; only a failure exits nonzero. `--all-projects` without `--idle` is a usage error. Never automatic.

`clean` then measures again and reports what it freed, in total and per category. Image bytes are not among those categories. Run records are a category of their own. `--dry-run` only lists sizes and what the same flags would remove.

### `doctor` disk use

`doctor` shows disk use per category and suggests `clean --dry-run` above 20 GiB. It runs no maintenance and changes no pinfold state or artifacts. It reports allocated backing-file bytes without booting or reading a cache filesystem; catalog inspection needs no runtime. Failed preflight reports each missing host requirement's token ([runtime.md](runtime.md)).

### Project ownership locks

A launch holds shared project ownership before recording its run through box teardown. Deleting project state or caches requires exclusive project ownership and fresh eligibility checks while holding it; a cleanup measurement does not authorize a later deletion.

A detached owner's box holds shared project-maintenance ownership through teardown, including while kept without clients, so cleanup skips its project. Completed teardown releases it before the owner removes its locator or acknowledges teardown. The owner holds shared executable ownership until it exits.

## Updates

`pinfold update --check` reports whether a newer stable GitHub release is available. `pinfold update` downloads its host binary and `SHA256SUMS` from `adamaltmejd/pinfold` over HTTPS, verifies the binary, and atomically replaces the resolved executable. Command symlinks stay intact. Failed verification or installation leaves the installed binary intact.

Neither command needs a runtime or runs maintenance. There is no downgrade, automatic installation, or privilege escalation. An executable under Cargo's `target/.../debug` or `target/.../release` is not replaced.

Working host commands hold a shared lock on their executable for their lifetime. Installation requires an exclusive lock (`flock`) and refuses as `update-busy` while another working command is active, including across XDG state roots. A process whose executable was replaced before it acquired the lock must be rerun. Checksum failures name `checksum-mismatch`; development builds name `development-build`.

Before interactive `pinfold -- CMD` launches (stdin, stdout, and stderr all terminals), pinfold checks at most once per 24 hours and prints an update notice on stderr. The request has a 1-second total timeout. Failed checks are silent and count toward the interval. Top-level help and version, development builds, and noninteractive commands do not check.

Each such launch also compares all bundled profiles against their last observed fingerprint. Changes print `bundled-profiles-changed` once, independently of the network interval. No history creates a silent baseline; self-update records a missing baseline before replacement. Saved project settings and user profiles are preserved. `PINFOLD_NO_UPDATE_CHECK=1` disables both the update check and the `bundled-profiles-changed` notice.

## Pinned artifacts

Image agents report their own versions ([images.md](images.md#agent-stage)). The host Codex authentication helper is the only agent pin; it never enters a box.

### Shared downloader

Artifact and update downloads share a bounded HTTPS-only downloader. It ignores curl configuration, rejects HTTP redirects, caps artifact transfers at 512 MiB and 5 minutes, and checks SHA-256 before installation. Cancellation kills and reaps the transfer before startup cleanup.

### Pin files and embedded init

- **`crates/pinfold/host-helper.toml`:** Embedded at build time. Pins the Codex host helper (`codex-app-server`): its version and `darwin-arm64` asset. Installed into `~/.cache/pinfold/artifacts/codex/<version>/host-darwin-arm64/` on the first `up` with a `codex` or pi `openai-codex` login route. A missing recorded file reinstalls it; a checksum mismatch fails the login.
- **`crates/pinfold/vmm.toml`:** Pins the `darwin-arm64` Linux guest kernel, verified against its pinned digest. Built by `guest-kernel/` from a pinned kernel.org stable release verified against kernel.org's signature, without vsock loopback, with virtio-fs for shares, and with its config at `/proc/config.gz`. Installed into `~/.cache/pinfold/artifacts/vmm/<version>/darwin-arm64/` on the first `up`.
- **`crates/pinfold/builder.toml`:** Embeds the published archive URL and reviewed archive, raw-root, and recipe identities. `builder-root/` builds the `darwin-arm64` Linux guest bootstrap (see its README) with pinned `e2fsprogs` and `xfsprogs`; the `.tar.gz` holds only the 512 MiB read-only ext4 root (`root.ext4`). Pinfold acquires the archive over HTTPS into install staging. When the offline archive cache `~/.cache/pinfold/artifacts/builder/<archive-sha256>/` contains the archive, it is copied into staging instead. Either way, the archive is bounded to its pinned size. Acquisition, verification, and installation share one cancellable 300-second deadline. Installation verifies the staged archive's pinned size and SHA-256 before streaming only `root.ext4` and atomically publishing the complete `darwin-arm64/` install. The raw-root size and SHA-256 are verified before publication and before use (once per build transaction or standalone formatter run); a mismatch fails with `builder-integrity`.
- **Embedded init:** Not an artifact; always comes from the CLI's own build. The CLI writes its embedded `aarch64` Linux guest init to the cache once as `/init` in an initramfs, and boots every VM from it through VZ's Linux boot loader. Its root disk is its first block device.
