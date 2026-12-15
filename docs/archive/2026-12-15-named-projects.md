# Named host-free projects (2026-12-15)

Following the retirement of project-level host shares (#711) and `git-remote-pinfold`
Git branch crossing (#712), projects no longer correspond to a host directory or Git
checkout. A project is now identified solely by a validated lowercase name
(`[a-z0-9][a-z0-9._-]*`, up to 32 bytes), with configuration at
`~/.config/pinfold/projects/<name>/pinfold.toml`, state at
`~/.local/state/pinfold/projects/<name>/state.json`, disks `pin-<name>-home` and
`pin-<name>-project`, and guest root `/work/<name>`.

## Controls retired with host project roots

- **Project-root protected-path check (`check_roots_outside` / `check_host_paths`)**:
  Previously, `config edit`, `build`, `doctor`, and project launch checked that no
  pinfold protected path resolved inside the host project checkout. With no host
  project directory, no checkout is mounted or walked; protected-path refusal now
  applies strictly to explicit host folders declared under `mounts` in `pinfold.toml`,
  checked at each box start before any box or disk is created (Row 48).
- **Share-contains-project-root check**: Previously, a `share` mount whose host path
  contained the host project root was refused as `spec`. With no host project root,
  that check has no target and was removed.
- **Case sensitivity**: Project names are restricted to lowercase ASCII (matching
  profile names) so two projects differing only in case cannot collide on macOS's
  case-insensitive filesystem while holding distinct sha256-keyed locks, and so
  `localhost/pinfold/project-<name>` is always a valid OCI repository name.
