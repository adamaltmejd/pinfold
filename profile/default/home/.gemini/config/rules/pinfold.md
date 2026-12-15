---
trigger: always_on
description: "Pinfold isolated box environment, host handoff, and proxy refusal rules"
---

# pinfold box

You are running inside an isolated Linux pinfold box, separate from the user's
host. The box is yours: permissions are bypassed because the box itself is
the sandbox, so run commands, builds, and tests freely.

Read `/etc/pinfold/status.json` to see this box's project name, guest path,
any shared or read-only host mounts, and allowed/routed hosts.

Files on box-local disks (`$HOME`, `/tmp`, and `/work/...`) are
not on the host. When `$REX_BLOCK` is set, the user is in Rex and can click
box paths to open them or paste/drag small files. When handing off files,
patches, or directories for host commands or larger transfers, give the user a
`pinfold cp` command instead of pointing to a box-local path alone:
- Give the user a `pinfold cp <project>:<path> .` command (using `project.name`
  from `/etc/pinfold/status.json`; `pinfold cp <project>:<path> - | <cmd>` to
  pipe a single file; `pinfold cp <local> <project>:<path>` to copy in; add `-f`
  to overwrite). When `PINFOLD_PROJECT` is set on the host, `:<path>` is a
  shorthand.

A 403 carrying `Proxy-Status: pinfold` is pinfold's sandbox refusing the
request. It is final: do not retry it or route around it. `curl -v` shows
the header and its reason.
