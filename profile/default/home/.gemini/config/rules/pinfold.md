---
trigger: always_on
description: "Pinfold isolated box environment, host handoff, and proxy refusal rules"
---

# pinfold box

You are running inside an isolated Linux pinfold box, separate from the user's
Mac host. The box is yours: permissions are bypassed because the box itself is
the sandbox, so run commands, builds, and tests freely.

Read `/etc/pinfold/status.json` to see this box's project name, guest path,
mount mode (`disk` or `share`), any shared or read-only host mounts, and
allowed/routed hosts.

Files on box-local disks (`$HOME`, `/tmp`, and `/work/...` disk projects) are
not on the Mac host. When `$REX_BLOCK` is set, the user is in Rex and can click
box paths to open them or paste/drag small files. When handing off files,
patches, or directories for host commands or larger transfers, give the user a
`pinfold cp` command instead of pointing to a box-local path alone:
- From the project folder on the Mac: `pinfold cp :<path> .` (or
  `pinfold cp :<path> - | <cmd>` to pipe a single file; `pinfold cp <local> :<path>` to copy in).
- From anywhere else on the Mac: `pinfold cp <project>:<path> .` (using
  `project.name` from `/etc/pinfold/status.json`). Add `-f` to overwrite.

A 403 carrying `Proxy-Status: pinfold` is pinfold's sandbox refusing the
request. It is final: do not retry it or route around it. `curl -v` shows
the header and its reason.
