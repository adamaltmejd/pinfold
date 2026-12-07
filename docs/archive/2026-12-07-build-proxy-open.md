# Builds drop the host allowlist, 2026-12-07

Ticket #606, accepted by Adam on 2026-12-07.

## What changed

A build's RUN steps still have no network device but loopback, and the
vsock proxy is still their only way out. That proxy now lets out any name.
It keeps every other proxy rule: ports 443 and 80 only, the SNI check,
framing, and the refusal of IP literals and of names that resolve to
loopback, private, link-local, CGNAT and the other refused classes. A RUN
step still cannot reach the host's loopback or a private network. A host
or LAN service on a globally routed address is reachable by a name that
resolves to it, as it is for any allowlisted name in a box.

Removed: the initial build host list, `build_allow` in configuration,
`--allow HOST` on `build` and `image build`, the build egress log with
its cap and audit-failure path, and the build run record.

## Why

On 2026-12-03 rex's `pkgs.superlogical.com` and `blob.superlogical.com`
began redirecting to `dl.superlogical.com`. Every build that installed rex
broke until the new host was added. A vendor moving its download host
should not break a build.

The allowlist protected nothing in exchange. A build holds no secret: its
proxy has no routes, injects no credential and serves no login, and no
host auth, registry credential or agent disk enters the build VM. It runs
no model. The Containerfile's author already trusts every installer the
recipe runs, and that installer can fetch from any host it is allowed to
reach, so a per-host list does not bound what the recipe runs.

What still matters is that a recipe cannot reach the host machine or the
LAN. The address refusals do that, and they stay.

Keeping the proxy, rather than giving build VMs a tap device or NAT, keeps
those refusals in one place and needs no host network setup.

## The run record

A build wrote a launch record and an egress log under the run records
directory. Run records' guarantee (row 38) covers a box's run, one `up`;
rows 39 to 42 were already cut. Nothing but row 44's own test read a build's
record, so it went with the log.

## Box egress

Unchanged. Only `proxy::start_build` serves the open policy, and it takes
no egress, routes or log path. A box's proxy is still built from its spec's
allowlist by `proxy::start`, which still requires a log.
