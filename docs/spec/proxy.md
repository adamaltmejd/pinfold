# Egress proxy

Per-box egress proxy: listener, allowlist validation, DNS/IP refusals, HTTP/1.1 framing, TLS interception, routes, and audit log. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Overview and listener

One proxy runs inside the pinfold process per box, listening only on the box's vsock device for host port `3128` ([runtime.md](runtime.md)). It has no network listener and no authentication token: the box's own VM connection identifies it.

Egress is default deny. Only allowlisted hosts and routed hosts are reachable. When `egress` is present, guest work receives `HTTPS_PROXY` and `http_proxy` set to `http://127.0.0.1:3128`, and `NO_PROXY` and `no_proxy` set to `localhost,127.0.0.1,::1`.

## Allowlist and route validation

- `egress.allow` entries match an exact host name, or `.suffix` for that name and its subdomains.
- An entry ending in `.` refuses as `spec`, naming it.
- A suffix entry `.X` refuses as `spec`, naming it, when `X` is a public suffix or has one below it (for example `.com`, `.github.io`, `.amazonaws.com`). A `*.` or `!` rule counts as the name after it. Exact names are not checked. Validation uses the Public Suffix List pinned in the repository.
- A suffix entry containing an `xn--` label refuses the same way, because the list spells such suffixes in Unicode.
- A string route value must be `host:port` with a port in `1–65535`; anything else refuses as `spec`, naming the route.
- Route names are unique ignoring ASCII case; a collision refuses `up` as `spec` before creation.
- A route name or routed host covered by `NO_PROXY` (`localhost` and its subdomains, `127.0.0.1`, `::1`) refuses as `spec`.
- `PINFOLD_ALLOW` defaults to every host the box can reach by name, comma-separated: the allowlist the proxy applies (`egress.allow` plus a GitHub login route's redirect hosts), then the routed hosts; empty without egress. The spec's own env wins.

## DNS and IP refusals

### Lookup budget and dialing

- Host name lookup has a 10 s deadline.
- At most 192 lookups may be outstanding per process; a full budget fails as a lookup timeout does.
- Cancellation discards a result without dialing. An abandoned lookup holds nothing of pinfold's: no credential, socket, lock, or policy reference. (A lookup still in the system resolver is the sole exception to joining workers before completed teardown.)
- Resolve once, then dial the checked addresses in order: 10 s per address, 30 s total.

### Refused addresses

IP literals (`ip literal`) and names resolving to any of the following classes are refused:

| Class (log reason) | Range / meaning |
|---|---|
| `loopback` | Loopback |
| `unspecified` | `0.0.0.0/8` |
| `private` | Private (RFC 1918, IPv6 ULA) |
| `link-local` | Link-local |
| `cgnat` | `100.64.0.0/10` |
| `benchmark` | `198.18.0.0/15` |
| `ietf-protocol` | `192.0.0.0/24` |
| `multicast` | Multicast |
| `reserved` | `240.0.0.0/4` (including broadcast) |
| `site-local` | `fec0::/10` |
| `nat64 local-use` | `64:ff9b:1::/48` |

An IPv6 address embedding an IPv4 address (IPv4-mapped, IPv4-compatible, NAT64 `64:ff9b::/96`, 6to4) is checked as that IPv4 address.

### Ports and SNI

- `CONNECT` allows port `443` only; plain HTTP allows port `80` only. Other ports fail with `port not allowed`.
- On `CONNECT`, the TLS ClientHello SNI (read via `rustls`'s ClientHello acceptor) must equal the `CONNECT` host. Missing or mismatched SNI, or a malformed ClientHello, closes with no response.

## HTTP/1.1 framing and smuggling

- **`CONNECT`:** port `443` only, to an allowlisted host or a routed host. A routed host is always terminated, even when an allowlist entry (exact or `.suffix`) also names it. Any other allowlisted host's tunnel passes through unread. The `CONNECT` head is parsed the same way as plain HTTP.
- **Plain HTTP:** port `80` only, one request per connection.
- **Request framing:** `Content-Length` or HTTP/1.1 `Transfer-Encoding: chunked` only.
  - Chunked request bodies are decoded strictly and re-encoded cleanly upstream, discarding chunk extensions and trailers. A malformed or truncated chunked body aborts the exchange after headers were sent, closes the connection without a 400, and for a route logs `allowed` with a `null` status.
  - HTTP/1.0 `Transfer-Encoding`, other or duplicate transfer codings, `Transfer-Encoding` combined with `Content-Length`, ambiguous framing, bare LF, and any head the parser rejects (including folded headers) return 400.
- **`Connection` nomination:** every `Connection` field is split on commas, trimmed of SP and HTAB, stripped of empty members, and validated as an HTTP token before hop-by-hop removal.
  - Malformed options return 400 `malformed request`.
  - Nominating `Content-Length` or `Transfer-Encoding` returns 400 `ambiguous framing`.
  - Other nominated guest fields are removed ignoring ASCII case.
- **`Expect`:** never forwarded.
  - On HTTP/1.1, all `Expect` fields form one comma-separated list (empty members ignored). When it has a member and every member (trimmed of SP and HTAB, ignoring ASCII case) is `100-continue`, the proxy itself answers `100 Continue` once the request passes every check and the upstream is connected.
  - Any other `Expect` returns 417 `expectation unsupported`, before any other check of a parsed request.
  - HTTP/1.0 `Expect` is ignored.
- **Interim `1xx` responses:** on route responses, up to 8 interim `1xx` response blocks other than `101` are held until the final status line arrives and skipped for the logged status.
- **Limits and timeouts:**
  - The guest relay holds at most 96 connections to the proxy. Further clients wait in its listen backlog, and are not refused, until one closes: up to the 5 minute timeouts below when every relay is idle or its client never reads. Apple's VM process holds one descriptor per vsock connection and crashes at about 256, a limit observed and not documented by Apple, so the relay leaves room for execs, disks, and shares.
  - The proxy serves at most 192 connections and refuses more (`connection cap`). That bounds the owner against box work that opens vsock itself; clients of the relay normally stay below it.
  - The proxy enforces a header timeout (`header timeout`).
  - A tunnel is idle and closed only when neither direction carries bytes for 5 minutes; its log line names `idle timeout`.
  - A write blocked for 5 minutes closes the connection even when the other direction is active; its log line names `write timeout` unless either direction ended idle, which names `idle timeout`.
  - A fatal relay error closes both directions.

## TLS interception and box trust

The proxy uses `rustls` (`ring`) as the box-side TLS server for routed hosts and as the upstream TLS client (with `rustls-native-certs` for host roots). `ring` also generates the box CA keys and signatures.

- **Per-box CA:** at start, after routes resolve, the owner generates an ECDSA P-256 CA (`basicConstraints` critical, CA, path length 0) and one leaf naming every routed host, with its own P-256 key, valid from 1 day before start for 397 days.
- **Key confinement:** the CA key exists only until the leaf is signed; the leaf key stays in memory only. Neither reaches a file, record, argv, or the box.
- **Box-side TLS:** offers ALPN `http/1.1` only. A handshake the box aborts (such as a client that does not trust the CA) logs `closed` with reason `tls handshake`.
- **Intercepted request handling:** after the handshake, the proxy reads one origin-form request (any other form, or a fragment, returns an empty 400 `malformed request`) and serves it under the route rules: `Host` regenerated from the target, `Upgrade` dropped, framing, `Connection`, and `Expect` as for plain HTTP, `Connection: close` upstream, and one request per connection.
- **CA bundle injection:** a box with a routed host gets `/etc/ssl/certs/ca-certificates.crt` replaced, read-only, by the image's own file at that path followed by the box CA. If absent as a regular file reached without a symlink, startup fails naming the file.
  - The box gets `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, and `REQUESTS_CA_BUNDLE` pointing to that file.
  - PID 1 writes it into the root overlay before the root turns read-only; the rest of `/etc/ssl/certs` remains the image's.
  - A caller mount or disk at or above `/etc/ssl/certs/ca-certificates.crt`, or a caller env entry naming any of those three variables, refuses as `spec`.
  - A box with no routed host gets none of this and no CA.

## Routes and scoping

### Host-service routes

A string route maps a name to one host service (for example `api.internal → 127.0.0.1:7777`). Plain HTTP only; `Host` is rewritten and `Upgrade` is dropped (no WebSocket). `CONNECT` to a host-service route is refused. The host service authenticates its callers.

### Routed hosts

An injecting route with an `https` target is served at that target's host, and a login route at its agent's hosts, by their real names on port `443`; the route's name is only its label.

- An `https` target that is an IP address, ends in `.`, or uses another port refuses as `spec`.
- A routed host needs no allowlist entry.
- Two routes may serve one host only with the same upstream (ignoring a trailing `/`), the same credential (same header names, `from` sources, and prefixes, or both the host's Codex login), and the same optional `methods` and `paths` scope; otherwise `spec`.
- A route label equal to a routed host, ignoring ASCII case, refuses as `spec`.
- Plain HTTP to a routed host refuses 403 `route`.

### Injecting routes

Form: `{ "to": ORIGIN, "headers": { NAME: { "from": VAR, "prefix": "…" } } }`, with optional non-empty `methods` and `paths` arrays. An empty `methods` or `paths` array refuses as `spec`.

- `to` is an `http://` or `https://` origin.
  - An `http` target is served as a host service at `http://<route>/path`.
  - An `https` target is served at `https://<to's host>/path`, resolved and checked like an allowlisted host, and dialed over TLS with SNI and certificate verification against the host's roots.
- The proxy sets `Host` to `to`'s authority and sets each named header to `prefix` plus `$VAR`, replacing any header the box sent under that name.
- `from` resolves once per start per the `from` rules in [box.md](box.md); a missing value refuses as `spec`.
- Framing header names (`Host`, `Content-Length`, `Expect`, hop-by-hop) are refused.

### Method and path scoping

- **`methods`:** uppercase HTTP method tokens. Any unlisted method refuses 403 `route scope` before credential lookup or dialing. `X-HTTP-Method-Override`, `X-HTTP-Method`, and `X-Method-Override` are stripped from forwarded requests.
- **`paths`:** canonical path prefixes starting with `/`, without `%`, `;`, `\`, `//`, trailing `/` (except `/`), `.`, or `..`. Evaluated against the request path before any `base_path` is prepended:
  - Paths containing `//`, `\`, `;`, control characters, `.` or `..` segments, or percent-encoded `/`, `\`, `.`, `;`, or control characters refuse 403 `route scope` before credential lookup or dialing.
  - Paths not matching an allowed prefix on a segment boundary (`/v1` matches `/v1` and `/v1/...`, not `/v10`) refuse 403 `route scope` before credential lookup or dialing.
  - An invalid percent escape returns 400 `malformed request`.
  - `X-Original-URL` and `X-Rewrite-URL` are stripped from forwarded requests.

For agent login routes (`claude`, `github`, `codex`, `pi`), see [login-routes.md](login-routes.md).

## Audit log and Proxy-Status

### Egress log

Each run writes one JSON line per decision to `~/.local/state/pinfold/runs/<run_id>/egress.jsonl`, so reusing a box name starts an empty log. Intercepted requests are logged under their routed host's real name. No header value is ever written.

- **Common fields:** UTC timestamp (RFC 3339 to the second), host, decision, reason.
- **Route request fields:** also method, request path without its query, and upstream status (`null` when no status line arrived).
- **Size cap:** 128 MiB per box log. A complete encoded JSON line (including its newline) that would exceed the cap writes nothing; a line fitting exactly is appended. No rotation or truncation.
- **Fail-closed:** an append failure, cap exhaustion, or the proxy's serving ending on its own stops the box with `audit-log`. Either can prevent recording a request already forwarded upstream; teardown follows the owner notification.

### Refusal responses

Every refusal response (plain HTTP, `CONNECT`, or intercepted request, at any status) carries the exact reason string written to its log line and the header:

```text
Proxy-Status: pinfold; error=TOKEN; details="REASON"
```

- The `Proxy-Status` header (RFC 9209) is always sent.
- A `text/plain` body is sent only when the request parsed (a `CONNECT` whose target splits at its last `:` into a non-empty host and a port, valid or not, or a plain HTTP or intercepted head that passed the checks above) and its method is not `HEAD`. It states that pinfold refused the request, gives the reason, and states that allowed hosts and routes are set on the host.
- A refused parsed `HEAD` has no body and no `Content-Length`.
- Every refusal before the request parsed (including `connection cap` and a 400 from parsing the head or `CONNECT` target) has `Content-Length: 0` and no body.
- Neither form includes anything from the request.
- Unchanged: refusals with no response (`header timeout`, ClientHello checks), the empty 502 for an unreachable upstream, and responses relayed from an upstream.

| Refusal reason | `Proxy-Status` error |
|---|---|
| `not allowlisted`, `route`, `route scope`, `port not allowed`, `login lapsed`, `login credential query` | `http_request_denied` |
| `ip literal`, a refused address's class | `destination_ip_prohibited` |
| `malformed request`, `ambiguous framing`, `expectation unsupported` | `http_request_error` |
| `resolve failed` | `dns_error` |
| `connection cap` | `proxy_internal_response` |
| `header timeout`, `sni missing`, `sni mismatch`, `malformed clienthello` | no response |
