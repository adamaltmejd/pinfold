# Storage

Mounts, share admission, XFS disks, the disk CLI, and guest-to-host copy-stream validation. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Mounts and share admission

- **Kinds:** `readonly` (default, exposed read-only over virtio-fs) or `share` (exposes an existing canonical host directory writable, `.git` included). A box writes only to its disks, `/tmp`, and shares.
- **Host path checks:** mount hosts must resolve to existing directories (`readonly` mounts accept symlinks to directories); an unreadable or non-directory host path refuses as `spec`, naming it.
- **Share final symlink:** share sources must be plain directories. Admission resolves host ancestors without following a final source symlink.
- **No nesting below a mount:** a mount or disk whose destination lies below any mount's destination refuses as `spec`, so PID 1 creates and follows nothing inside a live host tree. Other nesting (such as inside a disk) applies whatever the spec's order. Two entries at the same lexical guest path (`.` and `..` resolved) refuse as `spec` before preparation.
- **Protected paths:** share admission resolves the protected paths ([projects.md#protected-paths](projects.md#protected-paths)) other than the project's own configuration files. A share source containing or contained by one refuses as `spec`, including targets of externally linked directories. These checks add no refusal for `readonly` mounts or disks.
- **Ownership:** a guest `chown` changes nothing on the host; every file created in a share belongs to the host user.
- **`safe.directory`:** a share destination Git would interpret as a `safe.directory` pattern or otherwise not literally, including a trailing `/*`, refuses as `spec`.
- **13-device cap:** a box attaches at most 13 disks and mounts, including pinfold's own (`/tmp` and each generated configuration directory); more refuse as `spec`. pinfold also counts a VM's devices itself before starting the VM.
- **Reserved guest paths:** a mount or disk guest path at or below `/proc`, `/sys`, `/dev`, `/tmp`, or `/etc/pinfold`, or at `/`, `/etc`, or `/etc/resolv.conf` (after resolving `.` and `..`), refuses as `spec`, naming it. (A box with a routed host also reserves paths at or above `/etc/ssl/certs/ca-certificates.crt`; see [proxy.md](proxy.md#tls-interception-and-box-trust).)
- **Control characters:** a mount or disk path holding an ASCII control character refuses as `spec`, naming the path.

## Disks

### Spec fields and creation

- A disk `name` is validated like a profile name and appears at most once per spec. A `name` starting with `pin-` refuses as `spec`: only a project creates such a disk (`pin-<name>-home`, `pin-<name>-project`; see [projects.md](projects.md)).
- `size` is a whole number followed by `G`, at least `1G`, default `64G`. It caps a newly created disk and is ignored for one that exists (`disk list` reports its size). A malformed `size` refuses as `spec`, naming it.
- A disk is created on first use, empty.

### Format, templates, and durability

- Each disk is an XFS image with reflink at `~/.local/state/pinfold/disks/<name>.xfs`, mode `0600`, formatted with `mkfs.xfs -m reflink=1` in the formatter VM. It has no labels and no owner beyond its attachments; its file, its attachments, and its records belong to one state root (another root naming the same disk gets its own).
- Each start's `/tmp` is an APFS clone of a 64 GiB XFS template in the state root. A build's 24 GiB work disk is an APFS clone of the build cache. Without a cache, and for each converter, it is a clone of an empty template beside the cache (formatted when absent).
- `pinfold disk list` reads each filled disk's primary XFS superblock on the host to report filesystem used/free bytes and inode usage (advisory while attached writable).
- The next `up` naming a disk pinfold created whose box never reached `ready` treats it as absent, removes it, and recreates it.
- Before `ready`, the guest syncs the home seeds; pinfold then fsyncs each new disk's image so a disk whose box reached `ready` holds them after host power loss.
- Every VZ disk (in box and job VMs) attaches in VZ's cached caching mode, and each writable disk attaches in VZ's full synchronization mode so guest flushes reach stable storage.

### Space reclamation

Deleted space returns to the host while the box runs:

- VZ offers discard on each writable drive. Init mounts each writable disk and `/tmp` with XFS's online `discard`, which punches holes in the image once the log commit that frees the extents is on disk. XFS frees deleted files in the background and commits its log at the latest every 30 s, so space follows a delete within about a minute.
- On a stop pinfold requests (lifecycle step 7; [runtime.md](runtime.md)), init also runs `FITRIM` on each writable disk for free extents of at least 1 MiB. It returns what no discard did: space freed under an older pinfold, or just before a VM ended without a stop. Init opens each writable disk's root at mount, so a root the box makes private is still trimmed.
- Discards of many scattered extents can be slow on a busy host. 5 s into a stop, init sets each drive's discard limit to 0, which fails queued and later ones at once, so they delay neither the sync nor the unmount.
- A failed or cut-off discard leaves space allocated until a later requested stop and fails nothing.

### Low host space

Disk images are sparse. When the host volume holding the state root is full, a box's writes fail behind its page cache and file contents are lost. pinfold therefore warns, then pauses boxes, and refuses nothing.

- **Warning, below 10 GiB available there:** `start`, `pinfold -- CMD`, and `cp` print one line on stderr, and `doctor` a finding. A project box's owner checks every 30 s and shows a macOS notification naming the project, once until space has recovered above 15 GiB. `box up` boxes have no such check: their caller watches its own host.
- **Pause, below 5 GiB:** from `ready`, every box's owner reads the free space at least every 100 ms and pauses the VM ([runtime.md](runtime.md#pause)) until 7.5 GiB is free. It prints one line on `box up`'s stderr and shows a notification naming the box; for a pause VZ refuses, the same two say so, once.
- The 5 GiB cover what boxes write before a pause takes hold (up to 2 GiB) and the dirty page cache a stop writes out (up to a fifth of a box's memory). Several large boxes stopped at once, or another program filling the volume, can still use it up; a stop that then loses writes is reported unclean.
- An undelivered notification is ignored. Build, converter, and formatter VMs never pause, nor does `disk export`'s box, which keeps nothing.

### Attachment exclusivity and clean state

- **Attachment:** recorded at `up`, after the claim. One box may attach a disk writable; while it does, another `up` naming that disk refuses as `disk-in-use`. Multiple boxes may share a disk read-only while none attaches it writable. Attachments count until confirmed runtime removal and published retirement, or removal of that claim.
- **Unreadable claims:** a readable claim pins only its named disks, regardless of VMM liveness. A wholly unreadable claim fails closed, refusing deletion or attachment of any existing managed disk (attachment refuses as `disk-in-use`, naming the bad record). Starts using only new disks and measurement continue.
- **Preparation errors:** a preparation error (the formatter's included) is cleaned up as a failed `up` ([box.md](box.md)). Preparation stderr retains only its latest 64 KiB in memory and is escaped when reported.
- **Clean state:** a writable attachment records the disk unclean. A stop pinfold requests of a running box (step 7) records each disk clean once init's unmount reply reports success (not failure) and VM exit is confirmed (VZ's stopped state). A disk whose writable box ended on its own or whose owner died stays unclean: a read-only attachment refuses as `disk-unclean` until a writable attachment recovers it and ends with `down`.

## Disk CLI

`disk` prints human-readable output by default (sizes in B, KiB, MiB, and GiB as appropriate). A trailing `--json` selects structured output.

### `disk list [--json]`

Shows each disk's allocated storage, capacity, clean state, attachments, and recorded project name (for project disks when recorded in project state; none for caller-created disks or a disk whose project state is gone).

`disk list --json` prints one line per disk with exact byte counts (`null` for `used`, `free`, `inodes_used`, and `inodes_total` when unfilled or unreadable):

```json
{"name":NAME,"size":BYTES,"allocated":BYTES,"used":BYTES|null,"free":BYTES|null,"inodes_used":N|null,"inodes_total":N|null,"attached":[{"box":NAME,"readonly":BOOL}],"clean":BOOL}
```

### `disk resize NAME SIZE [--json]`

Grows an unattached, clean disk offline (`<n>G`, `n >= 1`, no-op when equal):

1. Marks the disk unclean before extending the backing file.
2. Mounts it in the formatter VM, runs `xfs_growfs -d`, and unmounts it.
3. Syncs the host image and clears the unclean mark on success.

Attached, missing or unfilled, unclean, and smaller target sizes are refused. With `--json`:

```json
{"event":"resized","disk":NAME,"old_size":BYTES,"new_size":BYTES}
{"event":"refused","disk":NAME,"reason":"disk-in-use"|"disk-missing"|"disk-unclean"|"spec","detail":TEXT}
```

### `disk rm NAME|--all [--json]`

- `disk rm NAME` removes a disk no box attaches and exits 0 if absent; an attached disk refuses as `disk-in-use`, exit 1.
- **Image lock:** `disk rm`, `disk resize`, and `rm` also try a nonblocking exclusive lock on the image before changing it, and refuse as `disk-in-use` (`rm`: `project-in-use`) while a VM holds it, writable or read-only ([runtime.md](runtime.md#vm-liveness)). Claims can be lost, or another pinfold version's; the VM's own lock cannot.
- `disk rm --all` snapshots the managed disks in this state root and attempts each ordinary removal. Attached disks stay intact; failures do not stop other removals, and any failure exits 1. Disks created after the snapshot are outside that pass; removal is not atomic across disks.

With `--json`:

```json
{"event":"removed","disk":NAME,"existed":BOOL}
{"event":"refused","disk":NAME,"reason":"disk-in-use"|"spec","detail":TEXT}
{"event":"failed","disk":NAME,"detail":TEXT}
```

### `disk export NAME DEST [--image IMAGE] [--json]`

Copies a stopped disk's files into a new host directory (explicitly requested untrusted bytes):

- Uses only `IMAGE` (default `localhost/pinfold/profile-base:latest`), with no profile, egress, host environment, or host destination mount. A missing image is not built or pulled automatically.
- Supplied init streams files from a read-only attachment.
- Existing, filled, clean, and unattached are checked under the disk claim lock; missing/unfilled, attached, and unclean refuse as `disk-missing`, `disk-in-use`, and `disk-unclean`. Export does not repair an unclean disk.
- Validates the stream under the rules in [Copy-stream validation](#copy-stream-validation).
- Success exits 0. With `--json`:

```json
{"event":"exported","disk":NAME,"destination":DEST}
```

## Copy-stream validation

Canonical untrusted guest-to-host transfer contract used by `disk export` and `box cp` (box-to-host). (The formatter, see [images.md](images.md#roles-and-lifecycle), and `box cp` into a box use the same stream format host→guest.)

| Limit | Value |
|---|---|
| Entries | 65,536 |
| Path or symlink target | 4,096 bytes |
| Path/target metadata total | 16 MiB |
| File contents (per file and total) | 64 GiB |
| Deadline (`disk export` only) | 300 s after box startup |

- **Rejection:** invalid framing, truncation, duplicate paths, ancestor or host-name collisions, special files, and traversal fail.
- **Symlinks:** copied as links, never followed on the host.
- **Modes and metadata:** regular files become `0644` or `0755` according to their executable bit; directories become `0755`. Ownership and special metadata do not cross.
- **Staging and publication:** private staging is removed on catchable failure; a hard kill may leave private staging, never a partial `DEST`. The destination root is `0700`. After successful transfer and teardown, publication must not replace any existing `DEST`. Every write error fails the transfer, but only `cp --force`, which removes an old target, syncs the copy against power loss. An existing `DEST` (a symlink included) refuses with exit 1 and `destination-exists` on stderr.

### `box cp`

Copies a file, symlink, or directory recursively between the host and a running box, running inside the box as the box user:

- Exactly one of `SRC` and `DST` starts with `:` to name a guest path; relative guest paths resolve against `$HOME` (or `/` when unset).
- `-` on the host side streams a single regular file from stdin or to stdout.
- Copying into an existing directory places the source inside it.
- Existing destinations refuse with `destination-exists` unless `--force` (`-f`) is given (unlike `disk export`, which never overwrites `DEST`).
- With `--force`, the old target stays whole until the new copy is complete and synced beside it. The two then swap atomically and the old one is removed, so a copy that fails or is killed leaves one of them whole at the target. Where a directory is involved and the filesystem cannot exchange two names (exFAT, some network filesystems), the copy fails and the old target is untouched.
- A mount point is never replaced. A guest target that holds a mount refuses as `spec`; a host mount inside an old target, on the host or in a share, is never emptied.
- An old target that cannot be removed after the swap (a read-only directory, a host mount) exits 1, naming where it was left. That leftover, and any a hard kill leaves, sits beside the target under a `.pinfold-cp-` name.
- Box-to-host copies validate the untrusted guest stream under the path, entry, size, symlink, mode, and staging rules above (without `disk export`'s 300 s post-startup deadline) and never follow symlinks on the host.
- On an absent box, or before startup completes, `box cp` exits 3 and says which on stderr, like `box exec`.
