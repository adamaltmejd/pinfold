# Threat model

This document specifies pinfold's attacker model, security controls, and
accepted risks (what is not protected). For the binding architecture index, see
[../ARCHITECTURE.md](../ARCHITECTURE.md).

## Attacker model and assumptions

- **Primary threat:** an agent reaching host data through its files,
  credentials, or network position.
- **Adversaries:** prompt injection can turn the agent against the user. Hostile
  models are also untrusted.
- **Deliberate exposure:** a share intentionally grants access to selected host
  files.
- **Trusted inputs:** image recipes, the launching user's environment (for
  `from` and `op`), and the first `op` binary on `PATH` are trusted by pinfold.

## Controls

| Control | Effect | Owning spec |
|---|---|---|
| No network | No interface except loopback. One vsock port (`3128`) to the box's own proxy. | [box.md](box.md) |
| Egress proxy | Default deny, allowlist by name, every decision logged. TLS to a routed host ends at the proxy, which sets `Host` and replaces the box's credentials with the host's. | [proxy.md](proxy.md), [login-routes.md](login-routes.md) |
| Kernel boundary | One VM per box, with its own guest kernel. | [runtime.md](runtime.md) |
| No privilege | Box work cannot gain privileges, and the root is read-only. Only the guest's PID 1 stays root. | [../ARCHITECTURE.md#always-applied](../ARCHITECTURE.md#always-applied) |
| VMM confinement | The VM runs in Apple's sandboxed Virtualization service, which pinfold does not configure. | [runtime.md](runtime.md) |
| Host files | Direct guest filesystem access reaches only declared mounts and disks. A writable share exposes its host files, Git metadata included, to modification. Share admission rejects the sources and destinations specified under [Mounts](storage.md#mounts-and-share-admission). Explicit `cp` and `disk export` retain their separate rules. | [box.md](box.md), [storage.md](storage.md) |
| Profiles and configuration | Directory admission excludes protected configuration and profile paths from folders and shares. | [projects.md#protected-paths](projects.md#protected-paths), [box.md](box.md) |

## Not protected

- **Project folders:** a project's folder exposes all its readable contents to
  the box, which can send them to any allowed host. A folder whose path lies
  inside a directory another box can write, or under a home directory reached
  through such a directory, is chosen by that box. A bind mount of a protected
  path is not recognized as inside it
  ([projects.md#protected-paths](projects.md#protected-paths)).
- **Model prompt exfiltration:** an agent with a model API can put the project's
  contents, or any share's, in a prompt to an allowed model endpoint.
- **Share contents, consistency, and hard links:** a share exposes all its
  readable contents, including ignored and untracked files, Git history, and
  repository configuration. Working files have no protection against deletion,
  corruption, or concurrent edits, no conflict detection, and no atomic
  snapshot. Reads may be stale or internally inconsistent, box Git reads can
  fail after host Git writes, and a failed write may still damage a file. No
  fixed visibility or recovery delay is guaranteed. A share file hard-linked to
  a file outside the share, Git objects from a local clone included, can be
  changed in place through the share.
- **Memory balloon surface:** the memory balloon (VZ's traditional balloon) is
  guest-reachable VMM surface that a box without it would not have. It is
  accepted for memory return ([runtime.md#memory](runtime.md#memory)).
- **Host execution of box-written files:** host execution or interpretation of
  box-written files is outside containment. This includes hooks and hook
  managers, build and package scripts, editor tasks and extensions, shell
  integrations, and Git configuration and attributes read by host tools.
  Attributes can select filters already configured on the host. The box can
  write Git hooks and configuration that run on the host at the user's next Git
  command. Matching ownership is no defense because box work uses the host uid.
- **Concurrent Git in one share:** host and box Git sharing one share can drop
  commits or mark files deleted on concurrent index or commit writes.
- **Cross-box coordination:** there is no cross-box coordination.
- **Symlinks, TOCTOU, and mount replacement:** symlinks resolve in the guest
  namespace and do not grant access to an otherwise unmounted host path; they
  can reach other paths already available in the box. Host tools following
  box-written symlinks can reach outside the share. Checking a file before using
  it is not an execution boundary: another process can replace it between check
  and use. Host creation of aliases or replacement of admitted mount sources
  while a box is running is outside the admission guarantee.
- **CDN fronting:** CDN fronting beyond the SNI check on hosts that are not
  routed.
- **Writable allowlisted services:** allowlisted services that accept writes
  (such as GitHub with a token or package registries).
- **Route credential authority:** a login or injecting route gives every process
  in the box the host credential's authority over every path and method
  permitted by its optional `methods` and `paths` scope (every path and method
  when omitted) at each host it serves, for every request any client sends
  there. It does not restrict provider operations inside an allowed path,
  inspect request bodies, guard against upstream double-decoding (`%252e`),
  query-parameter method overrides (`_method`), or upstream-specific path
  normalization beyond single-encoded `/`, `\`, `.`, `;`, and control
  characters, or prevent an upstream from returning credentials in its response
  ([login-routes.md](login-routes.md)).
- **Box CA trust and pinning:** a box that does not trust its CA, or pins
  certificates, cannot reach routed hosts. Trust in the box is configuration,
  not a control.
- **Rex relay:** the Rex relay ([projects.md](projects.md)) lets the box's Rex
  server reach the Mac Rex app. Accepted risks: macOS notifications the guest
  raises; clipboard writes while the guest's window is in front; following a
  link from the box, where clicking a loopback link makes the app forward a Mac
  loopback port into the box and open a guest-served page in the Mac browser,
  outside the box proxy; and Rex's own enforcement, which can change with a Rex
  build or a setting changed after the host is added.
- **Image recipes and builds:** image recipes are caller-trusted software.
  Builds use the separate image-preparation role ([images.md](images.md)). An
  image build holds no credential, so its proxy lets any name out; only the
  address refusals bound it.
- **1Password (`op`) CLI:** pinfold trusts the first `op` on the launching
  user's `PATH`, run with that user's environment, just as it trusts that
  environment for `from`. A profile or project file can name any 1Password item
  the user's `op` session can read, and pinfold puts its value where the file
  says: in the box's environment or in a route's header to the route's origin.
