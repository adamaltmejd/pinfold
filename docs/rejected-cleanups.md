# Rejected cleanups

Cleanup ideas an audit already turned down, each with what would re-admit it.
An audit adds what it rejects and deletes a line once the code it names is gone.

## Controls

- Drop init's check that a vsock peer is the host: never as a cleanup.
- Check only the dialed address in `core/network.rs`: a spec change that allows a name with any forbidden record.
- Drop `log.failed()` from the proxy's accept loop: never; it stops serving after an audit-log failure.
- Merge `read_head` and `read_line_capped` in `core/proxy/http.rs`: a form with the same byte limits and line endings.
- Trim `Expect` members with `trim_ascii`: a test that pins the RFC 9110 whitespace.
- Watch for session departure inside the command's I/O poll: a spec change; the watch must be independent.

## Behavior or wire format would change

- Drop `Drop for Daemon` in `init/builder.rs`: init aborts on panic; until then it is the only cleanup.
- Drop the session frame's `version`: a client can no longer meet an owner of another version; today Homebrew can upgrade pinfold under a live one.
- Drop `serde(default)` on the claim record's `images`: no owner that omits the field can still be running.
- Drop `Image.sources`, which `catalog.json` only records: a spec change to the catalog.
- Store `session_snapshot.rs`'s `Bytes` as `Vec<u8>` instead of hex: admission stops using JSON.
- Pass the box environment to init without the hex `PINFOLD_BOX_ENV_` keys: the exec transport is reworked.
- Drop the `OutputFailure` marker: a form that does not write to stderr again after a failed diagnostic.
- Send `write_diagnostics` through `process::diagnostic`: one that is async and stops on a signal.
- Fold `Plan::validate`'s guest checks into `validate_guests`: the same refusal still wins for a doubly bad spec.
- Drop the `seen` set in `core/disk_export.rs`: a duplicate path still refuses as `spec`.
- Read mkfs's stderr through the builder's `Tail`: the spec drops its 64 KiB bound for the builder's line count.

## Blocked by a library

- `core/runtime/terminal.rs` through nix's termios: nix keeps unknown flag bits on restore, and a check on a real terminal.
- `init/guest.rs`'s `open_pty` through nix: nix gains a close-on-exec `openpty`.
- `set_clock` through nix: its `time` feature is needed for something else.
- Drop `.truncate(false)` beside `.create(true)`: clippy stops requiring it.

## Costs more than it saves

- Edit a source that `core/image/preparation/job.rs` hashes, or a bundled profile recipe, only to tidy it: a functional change to that file; each edit rebuilds or reconverts images.
- `nix::fcntl::Flock` to `File::lock`: a rework of ownership; it spans many modules.
- One receive path for `core/cp.rs` and `core/disk_export.rs`: both use one runtime model.
- One `block_on` helper for the current-thread runtimes: their drop timing becomes the same.

## Tests

- Merge the two `tokens` helpers: they split on the same characters.
- Drop `only_bearer` on the real agents' requests: another block proves those requests.
- Drop the `run_id` and `box` checks in `records.rs`: another block tells two runs apart.
