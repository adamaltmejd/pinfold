# Code cleanup, 2026-11-30

The whole-tree cleanup pass on the `vz-runtime` branch, before it merges
to main (#530). It was run under the lean review rule: fix only silent,
costly findings, at most two Codex rounds per PR, and prefer a refusal.

## Numbers

Before is `a532571a` (after #537). After is `9d4d4e42` (after #546).

| | Before | After |
|---|---|---|
| Rust lines | 41129 | 39995 |
| Largest source file | pi/session.rs, 2429 | pi/session.rs, 2428 |
| ARCHITECTURE.md lines | 2567 | 2447 |
| Mac suite | 13 tests | 13 passed, 182 s |

Landed: 56 files, +1014/−2291 (net −1277). Of that, crates are
+833/−1967. The audits' possible net was about −1160, with tests not
counted. Written tickets opened: none.

## Landed

Each PR is one commit per module, and each was reviewed once by Codex at
high effort.

- #541, docs and tests: README and help text, e2e lib helpers, test
  blocks with no test assertion change.
- #543, runtime: one `pipe::Bounded` and `pipe::read_line`, exec's
  second stream, the VZ connector's shared slot, one `vm::format` for
  mkfs, `create_disk` as a trait default, and one PID 1 start preamble.
- #542, image and core: the image service layer, the claim's
  `CLAIMED` state, the tar wait, and the disk attachment re-read.
  - Its `disk_export` rewrite was reverted after review. A blocking
    write defeated the transfer deadline, and dropping the per-file sync
    hid writeback errors.
- #540, box, cli, pi, proxy and ca:
  - `take_claim`;
  - doctor's ready gate;
  - one session `Frame<T>`;
  - `require_repo` (the remote check covers it);
  - one proxy `client_hello`;
  - the BUNDLE re-export.

## Adam's list

All approved on 2026-11-30, as recommended.

1. **Crash checks (#544).** The last `exited_now` check at admission, the
   VZ watcher's Check, `Vm::stop`'s restart note and `stop_clean` are
   gone. A VM that ends after the handshake may be reported as `ready`
   then `exited`. Its disks stay unclean either way.
2. **Builder sockets (#545).** Build VMs use the claim's socket
   directory. The converter starts with `v.sock_3128` unlinked.
3. **Image marker (#545).** The image-directory ownership marker is
   gone. `clean` removes a 64-hex directory that the catalog does not
   name and no lease holds.
4. **Security wording (#546).** Restatement was cut. Review found two
   stated limits that had been dropped, and both were restored: an
   agent can send the project's contents to a model endpoint, and a
   compromised VMM has no host network.
5. **Tests (#546).**
   - Blocks deleted: credentials, privilege's setid scan, records'
     empty PATH, owner's `/tmp`, and share's second positive control.
   - Row 50 and its chain test removed.
   - Row 47's no-config clause cut.
   - Row 15 now runs on macOS.
   - Row 48 asserts the macOS mount-below refusal, with its control.
6. **Paths (#545).** Mount paths may hold commas. Control characters
   are still refused.

## Rejected

Each entry names the condition that would re-admit it.

- **Removing a serde default on run records:** live released records
  need it. Re-admit after a release whose records all carry the field.
- **A shared drain sink:** −1 line. Re-admit if a third copy appears.
- **Folding the early `builder-in-use` check:** it carries the spec's
  token. Re-admit if the token moves.
- **One project-verb set in main.rs:** net +3 lines, and it would need
  a helper guard. Re-admit if the set grows.
- **Folding `Cancellable` into the shared adapter:** it would change the
  boot handshake. Re-admit if the handshake gains a deadline.
- **Preparation's `input_disk` through `vm::format`:** it runs under the
  job's deadline and its `image-prepare:` reason. Re-admit if jobs drop
  their own deadline.
- **One BOOT encoder for both runtimes:** about line-neutral. Re-admit
  when the boot request next changes shape.
- **Merging the two orphan waits:** Firecracker's budget is per command
  and VZ's per call. Re-admit if one budget changes.
- **The formatter's stderr through the builder's Tail:** Tail caps at
  40 lines, and the spec keeps 64 KiB. Re-admit if the spec bound
  changes.
- **Folding session_io's departure watch into the command poll:** the
  spec requires the watch to be independent. Not re-admissible without
  a spec change.
- **Review findings on publish through a symlink planted in `images/`
  (#545):** only the host user can write there. Re-admit if anything
  but pinfold writes the store.
- **Rechecking the DNS deadline after the result (#540):** the host is
  allowlisted either way. Re-admit if a late result can change a
  decision.
